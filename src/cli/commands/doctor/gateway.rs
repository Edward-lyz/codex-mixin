use std::net::SocketAddr;
use std::time::Duration;

use crate::cli::commands::doctor::{DoctorCheck, DoctorFix, DoctorStatus};

pub(super) struct LiveGateway {
    pub(super) bind: SocketAddr,
}

// A reused port can serve a login page or an unrelated API with HTTP 200.
// Even older Mixin versions return an explicit ok flag in a small document.
async fn verify_health_report(mut response: reqwest::Response) -> Result<(), &'static str> {
    const MAX_HEALTH_BYTES: usize = 16 * 1024;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "could not read healthz report")?
    {
        if chunk.len() > MAX_HEALTH_BYTES - body.len() {
            return Err("healthz report exceeds 16 KiB");
        }
        body.extend_from_slice(&chunk);
    }
    match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(report) if report["ok"] == true => Ok(()),
        Ok(report) if report["ok"] == false => Err("healthz reported an unhealthy gateway"),
        _ => Err("healthz did not return a valid gateway health report"),
    }
}

pub(super) async fn check_gateway_runtime() -> (DoctorCheck, Option<LiveGateway>) {
    let runtime = match crate::cli::runtime::load_runtime_metadata() {
        Ok(Some(runtime)) => runtime,
        Ok(None) => {
            return (
                DoctorCheck::new(
                    "gateway",
                    "Local gateway",
                    DoctorStatus::Warning,
                    "gateway is not running",
                )
                .hint("codex-mixin service start")
                .fix(DoctorFix::StartGateway),
                None,
            );
        }
        Err(error) => {
            return (
                DoctorCheck::new(
                    "gateway",
                    "Local gateway",
                    DoctorStatus::Error,
                    "runtime metadata could not be read",
                )
                .detail(format!("{error:#}")),
                None,
            );
        }
    };
    match crate::cli::runtime::pid_is_running(runtime.pid) {
        Ok(false) => (
            DoctorCheck::new(
                "gateway",
                "Local gateway",
                DoctorStatus::Warning,
                format!(
                    "stale runtime metadata found: pid {} is not running",
                    runtime.pid
                ),
            )
            .detail(format!("bind {}", runtime.bind))
            .fix(DoctorFix::CleanStaleGatewayMetadata)
            .fix(DoctorFix::StartGateway),
            None,
        ),
        Err(error) => (
            DoctorCheck::new(
                "gateway",
                "Local gateway",
                DoctorStatus::Error,
                format!("could not inspect gateway pid {}", runtime.pid),
            )
            .detail(format!("{error:#}")),
            None,
        ),
        Ok(true) => {
            let url = format!(
                "http://{}/healthz",
                codex_mixin::config::client_address(runtime.bind)
            );
            // The runtime address belongs to this machine, even for a LAN bind.
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .redirect(reqwest::redirect::Policy::none())
                .build();
            let client = match client {
                Ok(client) => client,
                Err(error) => {
                    return (
                        DoctorCheck::new(
                            "gateway",
                            "Local gateway",
                            DoctorStatus::Error,
                            "could not build the local gateway health request",
                        )
                        .detail(format!("{error:#}")),
                        None,
                    );
                }
            };
            match client.get(&url).send().await {
                Ok(response) if response.status().is_success() => {
                    if let Err(message) = verify_health_report(response).await {
                        return (
                            DoctorCheck::new(
                                "gateway",
                                "Local gateway",
                                DoctorStatus::Error,
                                message,
                            )
                            .detail(url)
                            .hint("check the gateway port and run codex-mixin service logs -n 200"),
                            None,
                        );
                    }
                    let current_version = env!("CARGO_PKG_VERSION");
                    let live = Some(LiveGateway { bind: runtime.bind });
                    match runtime.version.as_deref() {
                        Some(version) if version != current_version => (
                            DoctorCheck::new(
                                "gateway",
                                "Local gateway",
                                DoctorStatus::Warning,
                                format!(
                                    "running as pid {} on {}, but gateway version {} does not match CLI version {}",
                                    runtime.pid, runtime.bind, version, current_version
                                ),
                            )
                            .hint("codex-mixin restart")
                            .fix(DoctorFix::StartGateway),
                            live,
                        ),
                        version => {
                            let mut check = DoctorCheck::new(
                                "gateway",
                                "Local gateway",
                                DoctorStatus::Ok,
                                format!("running as pid {} on {}", runtime.pid, runtime.bind),
                            );
                            if let Some(version) = version {
                                check = check.detail(format!("version {version}"));
                            }
                            (check, live)
                        }
                    }
                }
                Ok(response) => (
                    DoctorCheck::new(
                        "gateway",
                        "Local gateway",
                        DoctorStatus::Error,
                        format!("healthz returned {}", response.status()),
                    )
                    .detail(url)
                    .hint("codex-mixin restart"),
                    None,
                ),
                Err(error) => (
                    DoctorCheck::new(
                        "gateway",
                        "Local gateway",
                        DoctorStatus::Error,
                        "process is alive but healthz is unreachable",
                    )
                    .detail(format!("{error:#}"))
                    .hint("codex-mixin restart"),
                    None,
                ),
            }
        }
    }
}

pub(super) async fn check_gateway_models(
    bind: SocketAddr,
    gateway_api_key: Option<&str>,
) -> DoctorCheck {
    let url = format!(
        "http://{}/v1/models",
        codex_mixin::config::client_address(bind)
    );
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return DoctorCheck::new(
                "gateway_models",
                "Gateway models",
                DoctorStatus::Error,
                "could not build the models list request",
            )
            .detail(format!("{error:#}"));
        }
    };
    let mut request = client.get(&url);
    if let Some(key) = gateway_api_key {
        request = request.bearer_auth(key);
    }
    match request.send().await {
        Ok(response) if response.status().is_success() => {
            let body = match response.json::<serde_json::Value>().await {
                Ok(body) => body,
                Err(error) => {
                    return DoctorCheck::new(
                        "gateway_models",
                        "Gateway models",
                        DoctorStatus::Error,
                        "models list response is not valid JSON",
                    )
                    .detail(format!("{error:#}"));
                }
            };
            let Some(models) = body
                .get("data")
                .and_then(serde_json::Value::as_array)
                .filter(|models| {
                    models
                        .iter()
                        .all(|model| model["id"].as_str().is_some_and(|id| !id.trim().is_empty()))
                })
            else {
                return DoctorCheck::new(
                    "gateway_models",
                    "Gateway models",
                    DoctorStatus::Error,
                    "gateway /v1/models expected a data array of models with nonempty IDs",
                )
                .detail(url)
                .hint("check the gateway port and run codex-mixin service logs -n 200");
            };
            if models.is_empty() {
                DoctorCheck::new(
                    "gateway_models",
                    "Gateway models",
                    DoctorStatus::Error,
                    "gateway /v1/models returned an empty list; connected clients will have no models",
                )
                .detail(url)
            } else {
                DoctorCheck::new(
                    "gateway_models",
                    "Gateway models",
                    DoctorStatus::Ok,
                    format!("gateway /v1/models returned {} model(s)", models.len()),
                )
                .detail(url)
            }
        }
        Ok(response)
            if response.status() == reqwest::StatusCode::UNAUTHORIZED
                || response.status() == reqwest::StatusCode::FORBIDDEN =>
        {
            DoctorCheck::new(
                "gateway_models",
                "Gateway models",
                DoctorStatus::Error,
                format!(
                    "gateway rejected the models list request ({}); API key validation failed",
                    response.status()
                ),
            )
            .detail(url)
        }
        Ok(response) => DoctorCheck::new(
            "gateway_models",
            "Gateway models",
            DoctorStatus::Error,
            format!("gateway /v1/models returned {}", response.status()),
        )
        .detail(url),
        Err(error) => DoctorCheck::new(
            "gateway_models",
            "Gateway models",
            DoctorStatus::Error,
            "could not request the gateway models list",
        )
        .detail(format!("{url}: {error:#}")),
    }
}
