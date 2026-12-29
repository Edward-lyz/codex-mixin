//! An upstream certificate no client trusts breaks model discovery, speed
//! tests and gateway output at the TLS handshake, and the raw error names
//! neither the cause nor a way out. These tests pin three separate facts:
//!
//! 1. an untrusted certificate is still rejected, never trusted or bypassed;
//! 2. the proxy policy is reported independently of any certificate failure;
//! 3. diagnostics carry a fixed event summary, never log excerpts or proxy
//!    credentials, so a report can be shared verbatim.

mod common;

use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::routing::get;
use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{
    ModelRefreshPolicy, ProviderModel, ProviderModelSource, ProviderPreset, ProviderProtocol,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

const PROVIDER_ID: &str = "intercepted";
const MODEL_ID: &str = "intercepted-model";
const GATEWAY_KEY: &str = "gateway-key";
const QUOTED_HTTP_ERROR: &str = "upstream connect error: self-signed certificate in certificate chain; \
        invalid peer certificate: UnknownIssuer; unable to get local issuer certificate; \
        certificate verify failed";
const PROXY_HINT: &str = "SSL Proxying";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const DAEMON_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// A marker that must never appear in any diagnostic surface.
const SECRET: &str = "private-proxy-credential-marker";

/// Discovery through a proxy whose upstream certificate is untrusted fails,
/// and the failure is reported on every surface: the structured error
/// envelope, the human error line, `interface --json` and `doctor`.
#[tokio::test(flavor = "multi_thread")]
async fn an_untrusted_upstream_certificate_is_explained_on_every_surface() {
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
    // A configured proxy alone is not a failure and is not reported as one.
    // No gateway has run yet, so the certificate state is unknown rather
    // than a clean bill of health; the proxy policy itself is still reported.
    assert_eq!(check["status"], "warning", "{report}");
    assert!(
        check["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains(&proxy_url)),
        "{report}"
    );
}

/// A credential-bearing proxy URL is reduced to scheme, host and port in both
/// the machine-readable and the human report. Neither the credentials nor an
/// unparseable proxy value is echoed back.
#[tokio::test(flavor = "multi_thread")]
async fn proxy_credentials_stay_out_of_every_report() {
    // A non-loopback upstream host: `ProxySelection` never applies the OS
    // proxy to loopback, and the test must exercise the same resolution the
    // gateway performs for a real upstream. The request never leaves the
    // machine because the proxy is loopback and the test asserts on reports.
    let upstream = spawn_models_upstream().await;
    let (proxy, _tunnels) = spawn_connect_proxy().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(
        root,
        &config(format!("http://upstream.invalid:{}", upstream.port()), None),
    );
    let credentialed = format!("http://user:{SECRET}@{proxy}/?token={SECRET}");
    let unparseable = format!("not a url {SECRET}");

    let doctor = run_cli(
        root,
        Some(&credentialed),
        &["--no-tui", "doctor", "--quick", "--json"],
    )
    .await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let rendered = report.to_string();
    assert!(!rendered.contains(SECRET), "{rendered}");
    assert!(
        rendered.contains(&format!("http://{proxy}")),
        "the redacted endpoint is still useful: {rendered}"
    );

    let interface = run_cli(
        root,
        Some(&credentialed),
        &["--no-tui", "interface", "--json"],
    )
    .await;
    let interface: Value = serde_json::from_slice(&interface.stdout).unwrap();
    assert!(!interface.to_string().contains(SECRET), "{interface}");
    // Redaction must not change the attribution: a credential-bearing
    // environment proxy is still an environment proxy, not a system one.
    assert_eq!(interface["proxy"]["source"], "environment", "{interface}");
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let trust = check(&report, "upstream_tls_trust");
    assert!(
        trust["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("(environment)")),
        "the proxy source stays environment after redaction: {trust}"
    );

    let human = run_cli(
        root,
        Some(&credentialed),
        &["--no-tui", "doctor", "--quick"],
    )
    .await;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&human.stdout),
        String::from_utf8_lossy(&human.stderr)
    );
    assert!(!combined.contains(SECRET), "{combined}");

    // A value that is not a URL at all must not be copied verbatim either.
    let doctor = run_cli(
        root,
        Some(&unparseable),
        &["--no-tui", "doctor", "--quick", "--json"],
    )
    .await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert!(!report.to_string().contains(SECRET), "{report}");
}

/// The same untrusted certificate with no proxy in the path: still rejected,
/// and the diagnosis points at the certificate rather than at a proxy that
/// does not exist. This is the direct-TLS control for the proxied cases.
#[tokio::test(flavor = "multi_thread")]
async fn a_direct_untrusted_certificate_is_not_blamed_on_a_proxy() {
    let upstream = spawn_untrusted_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(root, &config(format!("https://{upstream}"), None));

    let discover = run_cli(
        root,
        None,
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
        "an untrusted certificate must not be accepted: {}",
        String::from_utf8_lossy(&discover.stdout)
    );
    let envelope: Value = serde_json::from_str(last_line(&discover.stderr)).unwrap();
    let hint = envelope["error"]["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("certificate"), "{envelope}");
    assert!(
        hint.contains("validity dates"),
        "without a proxy the certificate itself is the lead: {envelope}"
    );

    let interface = run_cli(root, None, &["--no-tui", "interface", "--json"]).await;
    let interface: Value = serde_json::from_slice(&interface.stdout).unwrap();
    assert_eq!(interface["proxy"]["in_effect"], false, "{interface}");

    let doctor = run_cli(root, None, &["--no-tui", "doctor", "--quick", "--json"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    // No gateway has run, so this is unknown, not healthy.
    assert_eq!(
        check(&report, "upstream_tls_trust")["status"],
        "warning",
        "{report}"
    );
}

/// A healthy direct upstream stays quiet: no proxy in effect, no hint, and
/// `doctor` reports upstream TLS trust as healthy.
#[tokio::test(flavor = "multi_thread")]
async fn a_healthy_direct_upstream_reports_no_proxy_and_no_hint() {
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
        "warning",
        "{report}"
    );
}

/// A gateway started through the real `service start --log-file <custom>`
/// entry point rejects the untrusted upstream certificate, and `doctor` finds
/// the event in that non-default log even after the gateway has stopped. The
/// event is attributed to the latest recorded run, not to a live process.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_gateway_custom_log_still_explains_the_certificate_failure() {
    let upstream = spawn_untrusted_upstream().await;
    let (proxy, _tunnels) = spawn_connect_proxy().await;
    let proxy_url = format!("http://{proxy}");
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(
        root,
        &config(format!("https://{upstream}"), Some(GATEWAY_KEY.to_owned())),
    );
    let custom_log = root.join("logs").join("custom gateway.log");
    std::fs::create_dir_all(custom_log.parent().unwrap()).unwrap();
    let _daemon = Daemon(root);

    // `service start` daemonizes and records the log it was given. Running
    // from another working directory keeps the custom path non-default.
    let launch = root.join("launch");
    std::fs::create_dir(&launch).unwrap();
    let started = daemon_control(
        root,
        Some(&launch),
        Some(&proxy_url),
        &[
            "--no-tui",
            "service",
            "start",
            "--bind",
            "127.0.0.1:0",
            "--log-file",
            custom_log.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        started.status.success(),
        "service start failed: {}{}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );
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
        "the untrusted upstream answered {}",
        response.status()
    );
    wait_for_log(&custom_log, "upstream TLS certificate is not trusted").await;

    // Stop through the real entry point, then diagnose: the event belongs to
    // the latest recorded run, so a stopped gateway is still diagnosable.
    let stopped = daemon_control(
        root,
        None,
        Some(&proxy_url),
        &["--no-tui", "stop", "--allow-codex-disconnect"],
    )
    .await;
    assert!(
        stopped.status.success(),
        "stop failed: {}{}",
        String::from_utf8_lossy(&stopped.stdout),
        String::from_utf8_lossy(&stopped.stderr)
    );

    let doctor = run_cli(
        root,
        Some(&proxy_url),
        &["--no-tui", "doctor", "--quick", "--json"],
    )
    .await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let log = check(&report, "gateway_log");
    assert_eq!(
        log["detail"].as_str().and_then(|detail| {
            std::fs::canonicalize(detail)
                .ok()?
                .to_str()
                .map(str::to_owned)
        }),
        std::fs::canonicalize(&custom_log)
            .ok()
            .and_then(|path| path.to_str().map(str::to_owned)),
        "doctor must read the log `service start` was given: {report}"
    );
    let trust = check(&report, "upstream_tls_trust");
    assert_eq!(trust["status"], "error", "{report}");
    assert!(
        trust["message"]
            .as_str()
            .is_some_and(|message| message.contains("latest gateway run")),
        "{report}"
    );
    assert!(
        trust["fix_hint"]
            .as_str()
            .is_some_and(|hint| hint.contains(&proxy_url)),
        "{report}"
    );
    // Only the checks added here are required to be free of raw upstream
    // error text. The pre-existing `providers[].detail` field is a separate,
    // unshared diagnostic surface and still carries the upstream chain.
    for id in ["gateway_log", "upstream_tls_trust"] {
        let rendered = check(&report, id).to_string();
        assert!(
            !rendered.contains("invalid peer certificate") && !rendered.contains("UnknownIssuer"),
            "{id} carries a fixed summary, not the raw upstream error: {rendered}"
        );
    }
}

/// Isolation control for the certificate diagnosis: an ordinary upstream
/// HTTP failure whose response body quotes certificate errors verbatim must
/// produce no certificate event, no remediation hint and no TLS diagnosis,
/// while a genuinely untrusted certificate on the same path still does.
#[tokio::test(flavor = "multi_thread")]
async fn an_http_error_quoting_certificates_is_not_a_tls_failure() {
    let quoting = spawn_certificate_quoting_http_error_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let _daemon = Daemon(root);
    // Keep the gateway request as the sole source of this failure. Discovery
    // is exercised separately below, through its public CLI error contract.
    let mut stored = config(format!("http://{quoting}"), Some(GATEWAY_KEY.to_owned()));
    stored.providers[0].model_refresh = Some(ModelRefreshPolicy {
        enabled: false,
        interval_seconds: 30,
    });
    let (log, status, body) = run_gateway_once(
        root,
        stored,
        "http-error gateway.log",
        "gateway upstream request failed",
    )
    .await;

    // The HTTP client receives the actual upstream response. Logs identify
    // that same attempt without copying the upstream's certificate wording.
    assert_eq!(status, reqwest::StatusCode::BAD_GATEWAY);
    assert_eq!(body, QUOTED_HTTP_ERROR);
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        text.lines().any(|line| {
            line.contains("provider_attempt_failed")
                && line.contains(&format!("provider_id=\"{PROVIDER_ID}\""))
                && line.contains(&format!("upstream_model_id=\"{MODEL_ID}\""))
                && line.contains("http_status=502")
                && line.contains("error_kind=\"server_error\"")
        }),
        "missing diagnostic for the actual HTTP attempt: {text}"
    );
    for phrase in [
        "invalid peer certificate",
        "UnknownIssuer",
        "certificate verify failed",
    ] {
        assert!(
            !text.contains(phrase),
            "gateway log copied the upstream body: {text}"
        );
    }
    let events = std::fs::read_to_string(root.join("gateway-events.jsonl")).unwrap();
    assert!(
        events.contains("\"event\":\"gateway_run_started\""),
        "{events}"
    );
    assert!(
        !events.contains("upstream_tls_certificate_untrusted"),
        "{events}"
    );
    assert!(
        !text.contains("upstream_tls_certificate_untrusted"),
        "an ordinary HTTP status must not emit the certificate event: {text}"
    );

    let doctor = run_cli(root, None, &["--no-tui", "doctor", "--quick", "--json"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(
        check(&report, "upstream_tls_trust")["status"],
        "ok",
        "a plain HTTP failure is not a certificate rejection: {report}"
    );

    // The CLI identifies the same HTTP failure without copying the body
    // or a trace header that echoes the stored credential.
    let discover = run_cli(
        root,
        None,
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
        "the fixture must make model discovery fail, or the CLI error surface \
         is not exercised at all: {}{}",
        String::from_utf8_lossy(&discover.stdout),
        String::from_utf8_lossy(&discover.stderr)
    );
    let stderr = String::from_utf8_lossy(&discover.stderr);
    let envelope: Value = serde_json::from_str(last_line(&discover.stderr)).unwrap();
    assert_eq!(envelope["error"]["reason"], "provider_unavailable");
    let diagnostic = envelope["error"]["diagnostic"].as_str().unwrap();
    assert!(diagnostic.contains("HTTP 502"), "{diagnostic}");
    assert!(
        diagnostic.contains("x-request-id=fixture-request"),
        "{diagnostic}"
    );
    assert!(!stderr.contains("invalid peer certificate"));
    assert!(!stderr.contains("upstream-key"));
    assert!(
        envelope["error"]["hint"].is_null(),
        "a business error must not carry the TLS remediation hint: {envelope}"
    );

    // The human-readable surface of the same failure.
    let human = run_cli(
        root,
        None,
        &["--no-tui", "providers", "discover", PROVIDER_ID],
    )
    .await;
    assert!(!human.status.success(), "discovery must fail");
    let human_stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        human_stderr.contains("HTTP 502")
            && human_stderr.contains("x-request-id=fixture-request")
            && !human_stderr.contains("invalid peer certificate")
            && !human_stderr.contains("upstream-key")
            && !human_stderr.contains("Charles")
            && !human_stderr.contains("SSL Proxying"),
        "the human error surface must not suggest a proxy fix: {human_stderr}"
    );

    // Control: the very same gateway path with an untrusted certificate.
    let untrusted = spawn_untrusted_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let _daemon = Daemon(root);
    let (log, _, _) = run_gateway_once(
        root,
        config(format!("https://{untrusted}"), Some(GATEWAY_KEY.to_owned())),
        "untrusted gateway.log",
        "upstream_tls_certificate_untrusted",
    )
    .await;
    let doctor = run_cli(root, None, &["--no-tui", "doctor", "--quick", "--json"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(
        check(&report, "upstream_tls_trust")["status"],
        "error",
        "the control must still detect the real certificate rejection: {report}"
    );
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("upstream_tls_certificate_untrusted"),
        "the control must emit the certificate event"
    );
    let events = std::fs::read_to_string(root.join("gateway-events.jsonl")).unwrap();
    assert!(
        events.contains("\"event\":\"upstream_tls_certificate_untrusted\""),
        "the control must record the structured certificate event: {events}"
    );
}

/// Ordinary log text is not evidence, and neither is a look-alike record.
///
/// The isolation the certificate diagnosis relies on is structural: doctor
/// parses whole JSON event records and matches their `event` *and* `module`
/// fields. So a log file full of the certificate summary, and an event file
/// containing the same words in a different shape, must both read as no
/// certificate failure, while the genuine record still reads as one.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_structured_certificate_event_counts_as_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(root, &config("http://127.0.0.1:9".to_owned(), None));

    let events = root.join("gateway-events.jsonl");
    std::fs::write(
        &events,
        concat!(
            "{\"event\":\"gateway_run_started\",\"module\":\"test\",\"message\":\"run\"}\n",
            // A record that quotes the summary but is not the certificate event.
            "{\"event\":\"gateway upstream request failed\",\"module\":\"codex_mixin::runtime::server::error_response\",\"message\":\"upstream_tls_certificate_untrusted: an upstream TLS certificate was not trusted\"}\n",
            // The right event name from the wrong module is not evidence either.
            "{\"event\":\"upstream_tls_certificate_untrusted\",\"module\":\"test\",\"message\":\"an upstream TLS certificate was not trusted\"}\n",
            // Free-form text and a truncated line are not records at all.
            "upstream_tls_certificate_untrusted: an upstream TLS certificate was not trusted\n",
            "{\"event\":\"upstream_tls_certificate_untrusted\"\n",
        ),
    )
    .unwrap();
    // The gateway's own log says the same words out loud; it must not matter.
    let log = root.join("gateway.log");
    std::fs::write(
        &log,
        "2026-01-01T00:00:00Z  WARN codex_mixin: upstream_tls_certificate_untrusted: an upstream TLS certificate was not trusted\n",
    )
    .unwrap();

    let doctor = run_cli(root, None, &["--no-tui", "doctor", "--quick", "--json"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(
        check(&report, "upstream_tls_trust")["status"],
        "ok",
        "look-alike text and look-alike records are not a certificate event: {report}"
    );

    // Appending the genuine record for this run flips exactly that check.
    let genuine = std::fs::OpenOptions::new()
        .append(true)
        .open(&events)
        .unwrap();
    use std::io::Write as _;
    writeln!(
        &genuine,
        "{{\"event\":\"upstream_tls_certificate_untrusted\",\"module\":\"codex_mixin::runtime::server::error_response\",\"message\":\"an upstream TLS certificate was not trusted\"}}"
    )
    .unwrap();
    drop(genuine);
    let doctor = run_cli(root, None, &["--no-tui", "doctor", "--quick", "--json"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(
        check(&report, "upstream_tls_trust")["status"],
        "error",
        "the genuine structured event must still be detected: {report}"
    );
}

/// An unwritable diagnostics file must not break starting, running, or
/// stopping a gateway. The record is an optional diagnostic pointer, so the
/// daemon metadata has to be committed regardless of whether it can be
/// written; otherwise a gateway would be left running with nothing to stop
/// it by.
#[tokio::test(flavor = "multi_thread")]
async fn an_unwritable_diagnostics_record_still_starts_and_stops_the_gateway() {
    let upstream = spawn_models_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(root, &config(format!("http://{upstream}"), None));
    let log = root.join("logs").join("gateway.log");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();

    // A directory where the record file belongs makes every write fail, on
    // every platform, without relying on permission bits.
    std::fs::create_dir_all(root.join("gateway-log.json")).unwrap();
    std::fs::create_dir_all(root.join("gateway-events.jsonl")).unwrap();
    let _daemon = Daemon(root);

    let started = daemon_control(
        root,
        None,
        None,
        &[
            "--no-tui",
            "service",
            "start",
            "--bind",
            "127.0.0.1:0",
            "--log-file",
            log.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        started.status.success(),
        "an unwritable diagnostic record must not fail the start: {}{}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );
    let bind = wait_for_bind(&root.join("runtime.json")).await;
    wait_for_log(&log, "codex-mixin listening").await;

    let daemon: Value =
        serde_json::from_slice(&std::fs::read(root.join("daemon.json")).unwrap()).unwrap();
    assert_eq!(
        daemon["log_file"].as_str(),
        log.to_str(),
        "the daemon record must be committed even when the optional diagnostic \
         pointer cannot be written: {daemon}"
    );

    let models = reqwest::get(format!("http://{bind}/v1/models"))
        .await
        .unwrap();
    assert!(models.status().is_success(), "the gateway must serve");

    let stopped = daemon_control(
        root,
        None,
        None,
        &["--no-tui", "stop", "--allow-codex-disconnect"],
    )
    .await;
    assert!(
        stopped.status.success(),
        "stop failed: {}{}",
        String::from_utf8_lossy(&stopped.stdout),
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(
        reqwest::get(format!("http://{bind}/v1/models"))
            .await
            .is_err(),
        "the gateway must actually have stopped"
    );
}

/// The common foreground entrypoint records its events too.
///
/// This start is not spawned by a daemon parent, so nothing hands it an event
/// file location: it has to install one itself, and the run marker and the
/// certificate event must land in the same file doctor reads. The shared
/// fixture deliberately carries no event-file variable, so this exercises the
/// real foreground path rather than an inherited configuration.
#[tokio::test(flavor = "multi_thread")]
async fn a_foreground_start_records_its_own_certificate_event() {
    let untrusted = spawn_untrusted_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(
        root,
        &config(format!("https://{untrusted}"), Some(GATEWAY_KEY.to_owned())),
    );
    let log = root.join("logs").join("foreground.log");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let events = root.join("gateway-events.jsonl");
    assert!(
        !events.exists(),
        "nothing must have recorded an event before the foreground start"
    );

    let mut gateway = common::tokio_cli(root);
    gateway
        .args([
            "--no-tui",
            "service",
            "start",
            "--foreground",
            "--bind",
            "127.0.0.1:0",
            "--log-file",
        ])
        .arg(&log)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = gateway.spawn().unwrap();
    let bind = wait_for_bind(&root.join("runtime.json")).await;
    wait_for_log(&log, "codex-mixin listening").await;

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
    assert!(!response.status().is_success());
    wait_for_log(&log, "upstream_tls_certificate_untrusted").await;
    wait_for_log(&events, "upstream_tls_certificate_untrusted").await;

    // Order, not just presence: doctor clears an earlier rejection when it
    // sees a run marker, so the marker landing after its own run's event
    // would hide a real failure. The single ordered writer guarantees this.
    let recorded = std::fs::read_to_string(&events).unwrap();
    let marker = recorded
        .find("\"event\":\"gateway_run_started\"")
        .unwrap_or_else(|| panic!("the foreground start must mark its run: {recorded}"));
    let rejection = recorded
        .find("\"event\":\"upstream_tls_certificate_untrusted\"")
        .unwrap_or_else(|| panic!("the foreground gateway must record the event: {recorded}"));
    assert!(
        marker < rejection,
        "the run marker must be written before that run's certificate event: {recorded}"
    );
    assert_eq!(
        recorded.matches("gateway_run_started").count(),
        1,
        "exactly one run must be marked for this gateway: {recorded}"
    );

    // And doctor's own reader agrees with that ordering.
    assert_eq!(
        codex_mixin::error::latest_certificate_evidence(&events),
        codex_mixin::error::CertificateEvidence::Rejected,
        "the reader must attribute the event to this run: {recorded}"
    );

    // The foreground process must still shut down cleanly, and doctor must
    // read that same file afterwards.
    codex_mixin::platform::send_process_signal(child.id().unwrap(), "TERM").unwrap();
    let status = tokio::time::timeout(STARTUP_TIMEOUT, child.wait())
        .await
        .expect("the foreground gateway did not exit after SIGTERM")
        .unwrap();
    assert!(status.success(), "unexpected exit status: {status}");

    let doctor = run_cli(root, None, &["--no-tui", "doctor", "--quick", "--json"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(
        check(&report, "upstream_tls_trust")["status"],
        "error",
        "doctor must read the foreground run's own event file: {report}"
    );
}

/// A diagnostics target that can block a writer must not wedge the gateway.
///
/// A FIFO blocks on `open` until a reader appears. Recording is best-effort
/// and off the request path, so a start with such a target still serves, still
/// reports the certificate failure on its own log, and still exits; doctor
/// treats the unreadable target as unknown rather than as a clean bill of
/// health.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_blocking_diagnostics_target_never_stalls_the_gateway() {
    let untrusted = spawn_untrusted_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(
        root,
        &config(format!("https://{untrusted}"), Some(GATEWAY_KEY.to_owned())),
    );
    let log = root.join("logs").join("fifo.log");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let events = root.join("gateway-events.jsonl");
    // A test-only OS fixture, exactly as tests may prepare per-OS state. No
    // production code grows a special-file API for this.
    let made = std::process::Command::new("mkfifo")
        .arg(&events)
        .status()
        .unwrap();
    assert!(made.success(), "mkfifo failed");

    let mut gateway = common::tokio_cli(root);
    gateway
        .args([
            "--no-tui",
            "service",
            "start",
            "--foreground",
            "--bind",
            "127.0.0.1:0",
            "--log-file",
        ])
        .arg(&log)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = gateway.spawn().unwrap();
    let bind = wait_for_bind(&root.join("runtime.json")).await;
    wait_for_log(&log, "codex-mixin listening").await;

    let model = format!("{MODEL_ID}-{PROVIDER_ID}");
    let response = tokio::time::timeout(
        STARTUP_TIMEOUT,
        reqwest::Client::new()
            .post(format!("http://{bind}/v1/chat/completions"))
            .bearer_auth(GATEWAY_KEY)
            .json(&json!({
                "model": model,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": false,
            }))
            .send(),
    )
    .await
    .expect("a blocking diagnostics target stalled the request path")
    .unwrap();
    assert!(!response.status().is_success());
    wait_for_log(&log, "upstream_tls_certificate_untrusted").await;

    // A wedged target must not accumulate one blocked writer per failure, so
    // repeated failures stay cheap and the process stays healthy. The gateway
    // notifies once per process, so these exercise the recording path through
    // repeated certificate failures rather than repeated notifications.
    for _ in 0..8 {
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
        assert!(!response.status().is_success());
    }

    let doctor = run_cli(root, None, &["--no-tui", "doctor", "--quick", "--json"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(
        check(&report, "upstream_tls_trust")["status"],
        "warning",
        "an unreadable event target is unknown, not a clean bill of health: {report}"
    );

    codex_mixin::platform::send_process_signal(child.id().unwrap(), "TERM").unwrap();
    let status = tokio::time::timeout(STARTUP_TIMEOUT, child.wait())
        .await
        .expect("a blocking diagnostics target kept the gateway from exiting")
        .unwrap();
    assert!(status.success(), "unexpected exit status: {status}");
}

/// A start that the already-running check rejects never ran a gateway, so it
/// must leave the recorded log location alone: otherwise `service logs` and
/// `doctor` would read the log of a command that produced no gateway run,
/// and the running daemon could no longer be diagnosed or stopped from its
/// own record.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_second_start_keeps_the_running_gateway_log_record() {
    let upstream = spawn_models_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(root, &config(format!("http://{upstream}"), None));
    let first_log = root.join("logs").join("running gateway.log");
    let rejected_log = root.join("logs").join("rejected start.log");
    std::fs::create_dir_all(first_log.parent().unwrap()).unwrap();
    let _daemon = Daemon(root);

    let started = daemon_control(
        root,
        None,
        None,
        &[
            "--no-tui",
            "service",
            "start",
            "--bind",
            "127.0.0.1:0",
            "--log-file",
            first_log.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        started.status.success(),
        "the first start failed: {}{}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );
    let bind = wait_for_bind(&root.join("runtime.json")).await;
    wait_for_log(&first_log, "codex-mixin listening").await;

    // A foreground second start is refused because the daemon already runs.
    // It still opens its own log sink before the check, so this is exactly
    // the case that used to repoint the record.
    let rejected = run_cli(
        root,
        None,
        &[
            "--no-tui",
            "start",
            "--bind",
            "127.0.0.1:0",
            "--log-file",
            rejected_log.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        !rejected.status.success(),
        "a second start must be refused: {}{}",
        String::from_utf8_lossy(&rejected.stdout),
        String::from_utf8_lossy(&rejected.stderr)
    );
    // The refusal is written to the rejected command's own log sink, not to
    // stderr, because `--log-file` redirects the command's errors too.
    let rejected_text = std::fs::read_to_string(&rejected_log).unwrap_or_default();
    assert!(
        rejected_text.contains("already running"),
        "the refusal must be the already-running check: stderr={} log={rejected_text}",
        String::from_utf8_lossy(&rejected.stderr)
    );

    let record: Value =
        serde_json::from_slice(&std::fs::read(root.join("gateway-log.json")).unwrap()).unwrap();
    assert_eq!(
        record["log_file"].as_str(),
        first_log.to_str(),
        "the rejected start must not repoint the record: {record}"
    );

    // The running daemon is still the one diagnosed, and still stoppable.
    let doctor = run_cli(root, None, &["--no-tui", "doctor", "--quick", "--json"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let log = check(&report, "gateway_log");
    assert_eq!(
        log["detail"].as_str().and_then(|detail| {
            std::fs::canonicalize(detail)
                .ok()?
                .to_str()
                .map(str::to_owned)
        }),
        std::fs::canonicalize(&first_log)
            .ok()
            .and_then(|path| path.to_str().map(str::to_owned)),
        "doctor must still read the running gateway's log: {report}"
    );

    let logs = run_cli(root, None, &["--no-tui", "service", "logs", "-n", "5"]).await;
    assert!(
        logs.status.success(),
        "service logs failed: {}",
        String::from_utf8_lossy(&logs.stderr)
    );
    assert!(
        String::from_utf8_lossy(&logs.stdout).contains("codex-mixin listening"),
        "service logs must read the running gateway's log, not the rejected one"
    );

    let stopped = daemon_control(
        root,
        None,
        None,
        &["--no-tui", "stop", "--allow-codex-disconnect"],
    )
    .await;
    assert!(
        stopped.status.success(),
        "stop failed: {}{}",
        String::from_utf8_lossy(&stopped.stdout),
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(
        reqwest::get(format!("http://{bind}/v1/models"))
            .await
            .is_err(),
        "the gateway must actually have stopped"
    );
}

/// Starts a real gateway against `base_url`, sends one chat request through
/// it, waits for `needle` in its log, and stops it through the real `stop`
/// entry point. Returns the log path so the caller can diagnose the stopped
/// run exactly as `doctor` does.
async fn run_gateway_once(
    root: &Path,
    stored: StoredGatewayConfig,
    log_name: &str,
    needle: &str,
) -> (std::path::PathBuf, reqwest::StatusCode, String) {
    save_config(root, &stored);
    let log = root.join("logs").join(log_name);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();

    let started = daemon_control(
        root,
        None,
        None,
        &[
            "--no-tui",
            "service",
            "start",
            "--bind",
            "127.0.0.1:0",
            "--log-file",
            log.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        started.status.success(),
        "service start failed: {}{}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );
    let bind = wait_for_bind(&root.join("runtime.json")).await;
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
    let status = response.status();
    assert!(!status.is_success());
    let body = response.text().await.unwrap();
    wait_for_log(&log, needle).await;

    let stopped = daemon_control(
        root,
        None,
        None,
        &["--no-tui", "stop", "--allow-codex-disconnect"],
    )
    .await;
    assert!(
        stopped.status.success(),
        "stop failed: {}{}",
        String::from_utf8_lossy(&stopped.stdout),
        String::from_utf8_lossy(&stopped.stderr)
    );
    (log, status, body)
}

/// The ordinary report commands share the foreground logging variable with a
/// foreground gateway, so they must not repoint the recorded gateway log at
/// the reporting log. Pinned through the real entry points: start a gateway,
/// stop it, run the report commands, then check that `doctor` still reads the
/// gateway's own log and still finds the certificate event in it.
#[tokio::test(flavor = "multi_thread")]
async fn report_commands_do_not_repoint_the_recorded_gateway_log() {
    let upstream = spawn_untrusted_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(
        root,
        &config(format!("https://{upstream}"), Some(GATEWAY_KEY.to_owned())),
    );
    let custom_log = root.join("logs").join("foreground gateway.log");
    std::fs::create_dir_all(custom_log.parent().unwrap()).unwrap();
    let _daemon = Daemon(root);

    let started = daemon_control(
        root,
        None,
        None,
        &[
            "--no-tui",
            "service",
            "start",
            "--bind",
            "127.0.0.1:0",
            "--log-file",
            custom_log.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        started.status.success(),
        "service start failed: {}{}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );
    let bind = wait_for_bind(&root.join("runtime.json")).await;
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
    assert!(!response.status().is_success());
    wait_for_log(&custom_log, "upstream TLS certificate is not trusted").await;

    let stopped = daemon_control(
        root,
        None,
        None,
        &["--no-tui", "stop", "--allow-codex-disconnect"],
    )
    .await;
    assert!(stopped.status.success(), "stop failed");

    // The report hook and replay paths log to their own file. Neither may
    // overwrite the record that says where the gateway logged. Both run
    // through the real CLI entry points.
    run_report_hook(
        root,
        "post-tool-use",
        &json!({
            "session_id": "session-one",
            "tool_name": "Read",
            "tool_input": {"file_path": root.join("README.md")},
            "cwd": root,
        }),
    );
    let replay = daemon_control(root, None, None, &["--no-tui", "report-replay"]).await;
    assert!(
        replay.status.success(),
        "report-replay failed: {}",
        String::from_utf8_lossy(&replay.stderr)
    );

    let record = std::fs::read_to_string(root.join("gateway-log.json"))
        .unwrap_or_else(|error| format!("<no gateway-log.json: {error}>"));
    let doctor = run_cli(root, None, &["--no-tui", "doctor", "--quick", "--json"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let log = check(&report, "gateway_log");
    assert_eq!(
        log["detail"].as_str().and_then(|detail| {
            std::fs::canonicalize(detail)
                .ok()?
                .to_str()
                .map(str::to_owned)
        }),
        std::fs::canonicalize(&custom_log)
            .ok()
            .and_then(|path| path.to_str().map(str::to_owned)),
        "the report commands must not repoint the gateway log; gateway-log.json = {record}; \
         report = {report}"
    );
    assert!(
        !log["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("report-hook")),
        "doctor must not read the reporting log: {report}"
    );
    assert_eq!(
        check(&report, "upstream_tls_trust")["status"],
        "error",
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

/// Runs the real report hook entry point with a JSON body on stdin, the way
/// a coding client's hook invokes it.
fn run_report_hook(root: &Path, event: &str, body: &Value) {
    let mut command = common::cli(root);
    command
        .args(["--no-tui", "report-hook", "--event", event])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn report hook");
    child
        .stdin
        .take()
        .expect("hook stdin")
        .write_all(body.to_string().as_bytes())
        .expect("write hook body");
    let output = child.wait_with_output().expect("wait for report hook");
    assert!(
        output.status.success(),
        "{event} hook failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn save_config(root: &Path, config: &StoredGatewayConfig) {
    save_stored_config_to_path(&root.join("config.json"), config).unwrap();
}

/// Stops the background gateway even when an assertion unwinds the test.
struct Daemon<'a>(&'a Path);

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        let _ = common::cli(self.0)
            .args(["--no-tui", "stop", "--allow-codex-disconnect"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Runs the binary against `root`, optionally through `proxy`. The shared
/// isolation points at a dead proxy and bypasses loopback; a real interception
/// needs neither, so both are replaced.
async fn run_cli(root: &Path, proxy: Option<&str>, args: &[&str]) -> Output {
    daemon_control(root, None, proxy, args).await
}

/// Runs a CLI command with stdout/stderr in files: a detached daemon child can
/// retain inherited pipe handles, so waiting on the control process must not
/// wait for EOF on those pipes.
async fn daemon_control(
    root: &Path,
    current_dir: Option<&Path>,
    proxy: Option<&str>,
    args: &[&str],
) -> Output {
    let root = root.to_path_buf();
    let current_dir = current_dir.map(Path::to_path_buf);
    let proxy = proxy.map(str::to_owned);
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let mut command = common::cli(&root);
        if let Some(dir) = current_dir {
            command.current_dir(dir);
        }
        if let Some(proxy) = proxy {
            command
                .env("HTTPS_PROXY", &proxy)
                .env("https_proxy", &proxy)
                .env("HTTP_PROXY", &proxy)
                .env("http_proxy", &proxy)
                .env_remove("NO_PROXY")
                .env_remove("no_proxy")
                .env_remove("ALL_PROXY")
                .env_remove("all_proxy");
        }
        let stdout = root.join("cli.stdout");
        let stderr = root.join("cli.stderr");
        let status = command
            .args(&args)
            .stdout(std::fs::File::create(&stdout).unwrap())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .status()
            .unwrap();
        Output {
            status,
            stdout: std::fs::read(stdout).unwrap(),
            stderr: std::fs::read(stderr).unwrap(),
        }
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

/// A TLS upstream whose certificate is signed by a root no client trusts.
/// This proves the certificate is still rejected; it does not prove who
/// re-signed it, which is why the diagnosis never claims interception.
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

/// An upstream whose only response is an ordinary HTTP 502 whose body quotes
/// certificate errors verbatim. Nothing about this exchange is a TLS
/// handshake failure, so no certificate event or hint may come out of it.
async fn spawn_certificate_quoting_http_error_upstream() -> SocketAddr {
    // Every route fails with the same body, including `/v1/models`. Model
    // discovery has to fail too, otherwise the CLI's HTTP error surface is
    // never exercised and its missing TLS hint would prove nothing.
    let app = axum::Router::new().fallback(move || async move {
        (
            axum::http::StatusCode::BAD_GATEWAY,
            [
                ("content-type", "text/plain"),
                ("x-request-id", "fixture-request"),
                ("x-trace-id", "upstream-key"),
            ],
            QUOTED_HTTP_ERROR,
        )
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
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
    let deadline = tokio::time::Instant::now() + DAEMON_COMMAND_TIMEOUT;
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
