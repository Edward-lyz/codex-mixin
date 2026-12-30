use std::collections::HashSet;
use std::time::Duration;

/// One probe is short so a dead listener fails quickly. A live process that
/// is busy preparing a large context view can miss a single probe, so the
/// status command retries before reporting the gateway as unavailable.
const HEALTH_PROBE_ATTEMPTS: usize = 3;
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const HEALTH_CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const HEALTH_PROBE_RETRY_DELAY: Duration = Duration::from_millis(400);
const MAX_HEALTH_REPORT_BYTES: usize = 4096;

use codex_mixin::catalog::official_models::{DefaultAccountIssue, default_account_issue};
use codex_mixin::config::{GatewayConfig, stored_config_path};
use codex_mixin::provider::{ProviderDefinition, ProviderReadinessStatus};
use codex_mixin::server::AppState;
use console::style;

use crate::cli::runtime::*;

mod config;
mod quota;
mod usage;

pub(in crate::cli) use config::{export_config, import_config, show_config};
pub(in crate::cli) use quota::{print_quota, quota};
pub(in crate::cli) use usage::{
    usage, usage_daily, usage_offline_turns, usage_series, usage_turns, warmup_status,
};

const ADD_PROVIDER_COMMAND: &str = "codex-mixin provider add --preset <preset> --key <key>";
const NOT_CONFIGURED: &str = "Codex Mixin is not configured yet.";

fn print_configuration_status(json_output: bool, configured: bool, message: &str, next: &str) {
    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "configured": configured,
                "config_path": stored_config_path(),
                "error": message,
                "next_command": next
            })
        );
    } else {
        println!("{message}");
        println!("Next: {next}");
        println!("Then: codex-mixin doctor");
    }
}

pub(in crate::cli) async fn status(json_output: bool) -> anyhow::Result<()> {
    let Some(config) = super::gateway_config_for_inspection()? else {
        print_configuration_status(json_output, false, NOT_CONFIGURED, ADD_PROVIDER_COMMAND);
        return Ok(());
    };
    // The inbound Codex login is not an outbound credential, so readiness is
    // judged on the pinned default instance only.
    if config.providers.is_empty()
        && let Some(issue) = default_account_issue(&config)
    {
        let account = config.default_openai_provider();
        let next = match (account, issue) {
            (None, _) => ADD_PROVIDER_COMMAND.to_owned(),
            (Some(provider), DefaultAccountIssue::Disabled) => {
                format!("codex-mixin --no-tui providers enable {}", provider.id)
            }
            (Some(_), DefaultAccountIssue::Unreadable | DefaultAccountIssue::Unavailable) => {
                "codex-mixin --no-tui providers list".to_owned()
            }
            (Some(provider), _) => {
                format!("codex-mixin --no-tui providers reauthorize {}", provider.id)
            }
        };
        let message = match account {
            Some(provider) => format!("ChatGPT account {}: {}", provider.id, issue.as_str()),
            None => NOT_CONFIGURED.to_owned(),
        };
        print_configuration_status(json_output, account.is_some(), &message, &next);
        return Ok(());
    }
    let committed = super::service::update_endpoint();
    let snapshot = gateway_snapshot_at(committed.unwrap_or(config.bind)).await?;
    let pending_bind = snapshot
        .records
        .runtime
        .as_ref()
        .map(|r| r.bind)
        .or(committed)
        .filter(|active| *active != config.bind)
        .map(|_| config.bind);
    if snapshot.health_error.is_some() {
        return print_gateway_unavailable(json_output, &snapshot, &config, committed, pending_bind);
    }
    let GatewaySnapshot {
        records,
        daemon_status,
        running_version,
        bind,
        healthz: url,
        activity,
        ..
    } = snapshot;
    let metadata = records.daemon;
    let gateway_version = running_version.as_deref().unwrap_or("unknown");
    let endpoint = format!("http://{}/v1", codex_mixin::config::client_address(bind));
    let readiness = provider_readiness_summary(&config.providers);
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "configured": true,
                "gateway_update_pending": committed.is_some(),
                "gateway_bind_pending": pending_bind,
                "daemon": daemon_status,
                "pid": metadata.as_ref().map(|metadata| metadata.pid),
                "log": metadata.as_ref().map(|metadata| metadata.log_file.clone()),
                "gateway": "running",
                "gateway_version": gateway_version,
                "config_revision": config_fingerprint()?,
                "activity": activity,
                "official_ech": codex_mixin::application::ech::status()?,
                "bind": bind,
                "healthz": url,
                "endpoint": endpoint,
                "provider_readiness": readiness.0,
                "provider_counts": {
                    "total": config.providers.len(),
                    "healthy": readiness.1,
                    "degraded": readiness.2,
                    "disabled": readiness.3,
                },
                "providers": provider_readiness_values(&config.providers),
            }))?
        );
        return Ok(());
    }
    println!("daemon: {}", daemon_status.replace('_', " "));
    if let Some(metadata) = &metadata {
        println!("pid: {}", metadata.pid);
        println!("log: {}", metadata.log_file.display());
    }
    println!("{} {gateway_version}", style("gateway-version:").dim());
    println!("{} {}", style("gateway:").dim(), style("running").green());
    println!("{} {url}", style("healthz:").dim());
    println!("{} {endpoint}", style("endpoint:").dim());
    let readiness_styled = match readiness.0 {
        "healthy" => style("healthy").green(),
        "degraded" => style("degraded").yellow(),
        _ => style("disabled").red(),
    };
    println!("{} {readiness_styled}", style("provider-readiness:").dim());
    println!(
        "{} {} total, {} healthy, {} degraded, {} disabled",
        style("providers:").dim(),
        config.providers.len(),
        style(readiness.1).green(),
        if readiness.2 > 0 {
            style(readiness.2).yellow()
        } else {
            style(readiness.2).dim()
        },
        if readiness.3 > 0 {
            style(readiness.3).red()
        } else {
            style(readiness.3).dim()
        },
    );
    for issue in provider_readiness_issue_descriptions(&config.providers) {
        println!("{} {issue}", style("provider-issue:").yellow());
    }
    Ok(())
}

/// Typed view of the local gateway process and its health endpoint, shared
/// by `status` rendering and service lifecycle decisions.
pub(in crate::cli) struct GatewaySnapshot {
    pub(in crate::cli) activity: serde_json::Value,
    pub(in crate::cli) records: GatewayRecords,
    pub(in crate::cli) daemon_status: &'static str,
    /// Version reported by the live runtime metadata, if any.
    pub(in crate::cli) running_version: Option<String>,
    pub(in crate::cli) bind: std::net::SocketAddr,
    pub(in crate::cli) healthz: String,
    /// `None` when `/healthz` answered with success.
    pub(in crate::cli) health_error: Option<String>,
    /// The recorded daemon or foreground process still exists. Distinct from
    /// [`Self::healthy`]: a stalled listener keeps this true.
    process_alive: bool,
}

impl GatewaySnapshot {
    pub(in crate::cli) fn healthy(&self) -> bool {
        self.health_error.is_none()
    }

    pub(in crate::cli) fn daemon_running(&self) -> bool {
        self.daemon_status == "running"
    }

    pub(in crate::cli) fn process_alive(&self) -> bool {
        self.process_alive
    }
}

fn inspect_gateway_processes() -> anyhow::Result<(GatewayRecords, &'static str, bool)> {
    let records = read_records()?;
    let daemon_status = match &records.daemon {
        Some(metadata) if pid_is_running(metadata.pid)? => "running",
        Some(_) => "stale",
        None => "not_started",
    };
    let runtime_alive = match &records.runtime {
        Some(runtime)
            if records
                .daemon
                .as_ref()
                .is_some_and(|daemon| daemon.pid == runtime.pid) =>
        {
            daemon_status == "running"
        }
        Some(runtime) => pid_is_running(runtime.pid)?,
        None => false,
    };
    Ok((records, daemon_status, runtime_alive))
}

pub(in crate::cli) async fn gateway_snapshot(
    config: &GatewayConfig,
) -> anyhow::Result<GatewaySnapshot> {
    gateway_snapshot_at(config.bind).await
}

/// When ownership records have already been cleared, an update must still
/// probe the endpoint its receipt identified rather than another saved address.
pub(in crate::cli) async fn gateway_snapshot_at(
    fallback: std::net::SocketAddr,
) -> anyhow::Result<GatewaySnapshot> {
    let (records, daemon_status, runtime_alive) =
        tokio::task::spawn_blocking(inspect_gateway_processes).await??;
    let live_runtime = records.runtime.as_ref().filter(|_| runtime_alive);
    let running_version = live_runtime.and_then(|runtime| runtime.version.clone());
    let bind = match (live_runtime, &records.daemon) {
        (Some(runtime), _) => runtime.bind,
        (None, Some(metadata)) => metadata.bind,
        (None, None) => fallback,
    };
    let healthz = format!(
        "http://{}/healthz",
        codex_mixin::config::client_address(bind)
    );
    let process_alive = runtime_alive || daemon_status == "running";
    let (activity, health_error) = probe_gateway_health(&healthz, process_alive).await?;
    // A successful response may already belong to a replacement process.
    // Never apply it to a version or PID from an older observation.
    let records = tokio::task::spawn_blocking(move || {
        records.ensure_current()?;
        anyhow::Ok(records)
    })
    .await??;
    Ok(GatewaySnapshot {
        activity,
        records,
        daemon_status,
        running_version,
        bind,
        healthz,
        health_error,
        process_alive,
    })
}

/// Another service can inherit a stopped gateway's port. Check the fields
/// shared by current and pre-activity Mixin gateways before trusting it.
async fn gateway_health_activity(
    mut response: reqwest::Response,
) -> anyhow::Result<serde_json::Value> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            body.len().saturating_add(chunk.len()) <= MAX_HEALTH_REPORT_BYTES,
            "gateway health report is too large"
        );
        body.extend_from_slice(&chunk);
    }
    let report: serde_json::Value = serde_json::from_slice(&body)?;
    anyhow::ensure!(
        report["ok"].as_bool() == Some(true)
            && matches!(
                report["provider_readiness"].as_str(),
                Some("healthy" | "degraded" | "disabled")
            ),
        "unexpected gateway health report"
    );
    Ok(report["activity"].clone())
}

/// Probe `/healthz`, retrying a transport failure. A busy gateway can miss one
/// short timeout without having exited.
async fn probe_gateway_health(
    healthz: &str,
    process_alive: bool,
) -> anyhow::Result<(serde_json::Value, Option<String>)> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(if process_alive {
            HEALTH_PROBE_TIMEOUT
        } else {
            HEALTH_CONNECT_TIMEOUT
        })
        .timeout(HEALTH_PROBE_TIMEOUT)
        .build()?;
    let mut last_error = None;
    for attempt in 0..HEALTH_PROBE_ATTEMPTS {
        match client.get(healthz).send().await {
            Ok(response) if response.status() == reqwest::StatusCode::OK => {
                return Ok(match gateway_health_activity(response).await {
                    Ok(activity) => (activity, None),
                    Err(error) => {
                        tracing::warn!(%error, "invalid gateway health report");
                        (
                            serde_json::Value::Null,
                            Some(format!(
                                "invalid Codex Mixin health report at {healthz}. Check which service is using this port."
                            )),
                        )
                    }
                });
            }
            Ok(response) => {
                return Ok((
                    serde_json::Value::Null,
                    Some(format!(
                        "gateway unhealthy: {healthz} returned {}",
                        response.status()
                    )),
                ));
            }
            Err(error) => {
                // Windows can spend seconds retrying a refused TCP connection.
                // A missing listener with no live gateway needs no retry; keep
                // the response deadline and retries for an existing busy one.
                let retry = process_alive || !error.is_connect();
                last_error = Some(error);
                if !retry {
                    break;
                }
            }
        }
        if attempt + 1 < HEALTH_PROBE_ATTEMPTS {
            tokio::time::sleep(HEALTH_PROBE_RETRY_DELAY).await;
        }
    }
    let error = last_error.expect("a failed probe records its error");
    Ok((
        serde_json::Value::Null,
        Some(format!("gateway not running at {healthz}: {error}")),
    ))
}

fn print_gateway_unavailable(
    json_output: bool,
    snapshot: &GatewaySnapshot,
    config: &GatewayConfig,
    committed: Option<std::net::SocketAddr>,
    pending_bind: Option<std::net::SocketAddr>,
) -> anyhow::Result<()> {
    let daemon_status = snapshot.daemon_status;
    let metadata = snapshot.records.daemon.as_ref();
    let healthz = &snapshot.healthz;
    let error = &snapshot.health_error;
    let process_alive = snapshot.process_alive();
    let readiness = provider_readiness_summary(&config.providers);
    let total = config.providers.len();
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "configured": true,
                "gateway_update_pending": committed.is_some(),
                "gateway_bind_pending": pending_bind,
                "daemon": daemon_status,
                "pid": metadata.map(|metadata| metadata.pid),
                "log": metadata.map(|metadata| metadata.log_file.clone()),
                "gateway": if process_alive { "unresponsive" } else { "stopped" },
                "gateway_version": snapshot.running_version,
                "config_revision": config_fingerprint()?,
                "healthz": healthz,
                "providers": {
                    "total": total,
                    "healthy": readiness.1,
                    "degraded": readiness.2,
                    "disabled": readiness.3,
                },
                "next_command": "codex-mixin service start",
                "error": error,
            }))?
        );
    } else {
        let label = if process_alive {
            style("unresponsive").yellow()
        } else {
            style("stopped").red()
        };
        println!("{} {label}", style("gateway:").dim());
        println!("{} {healthz}", style("healthz:").dim());
        println!(
            "{} {} total, {} healthy, {} degraded, {} disabled",
            style("providers:").dim(),
            total,
            readiness.1,
            readiness.2,
            readiness.3
        );
        println!("{} codex-mixin service start", style("→").cyan());
        if let Some(error) = error {
            println!("{} {error}", style("detail:").dim());
        }
    }
    Ok(())
}

fn provider_readiness_summary(
    providers: &[ProviderDefinition],
) -> (&'static str, usize, usize, usize) {
    let mut healthy = 0;
    let mut degraded = 0;
    let mut disabled = 0;
    for provider in providers {
        match provider.readiness().status {
            ProviderReadinessStatus::Healthy => healthy += 1,
            ProviderReadinessStatus::Degraded => degraded += 1,
            ProviderReadinessStatus::Disabled => disabled += 1,
        }
    }
    let status = if degraded > 0 {
        "degraded"
    } else if healthy > 0 {
        "healthy"
    } else {
        "disabled"
    };
    (status, healthy, degraded, disabled)
}

fn provider_readiness_values(providers: &[ProviderDefinition]) -> Vec<serde_json::Value> {
    providers
        .iter()
        .map(|provider| {
            serde_json::json!({
                "id": provider.id,
                "display_name": provider.display_name,
                "enabled": provider.enabled,
                "protocol": provider.protocol,
                "readiness": provider.readiness(),
            })
        })
        .collect()
}

fn provider_readiness_issue_descriptions(providers: &[ProviderDefinition]) -> Vec<String> {
    let mut descriptions = Vec::new();
    for provider in providers {
        let readiness = provider.readiness();
        if readiness.status != ProviderReadinessStatus::Degraded {
            continue;
        }
        let provider_name = single_line(&provider.display_name);
        if !provider.auth.is_configured() {
            descriptions.push(format!("{provider_name}: credentials are not configured"));
        }
        let available_models = provider
            .cached_models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<HashSet<_>>();
        let unavailable_models = provider
            .selected_models
            .iter()
            .filter(|model| !available_models.contains(model.as_str()))
            .map(|model| single_line(model))
            .collect::<Vec<_>>();
        if unavailable_models.is_empty() {
            if readiness.routable_model_count == 0 {
                descriptions.push(format!("{provider_name}: no enabled models are available"));
            }
        } else {
            descriptions.push(format!(
                "{provider_name}: model(s) currently unreachable: {}",
                unavailable_models.join(", ")
            ));
        }
        if let Some(error) = provider.models_refresh_error.as_deref() {
            descriptions.push(format!(
                "{provider_name}: model list refresh failed: {}",
                single_line(error)
            ));
        }
    }
    descriptions
}

fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(in crate::cli) async fn models(json_output: bool) -> anyhow::Result<()> {
    let models = codex_mixin::application::provider::gateway_model_directory().await?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&models)?);
    } else if models.is_empty() {
        eprintln!("No models are available in the current gateway configuration.");
        eprintln!(
            "Run `codex-mixin provider list` to check enabled providers and model selections."
        );
        eprintln!("Run `codex-mixin doctor --quick` to diagnose missing models.");
    } else {
        for entry in models {
            println!("{}", entry.model.id);
        }
    }
    Ok(())
}

pub(in crate::cli) async fn probe_web_search(force: bool, json_output: bool) -> anyhow::Result<()> {
    let config = GatewayConfig::from_stored_config()?;
    let state = AppState::new(config)?;
    let mut models = state.fetch_models().await?;
    crate::cli::progress_step("Explicit web search probe: upstream inference may be billed");
    let summary = state
        .probe_web_search_capabilities(&mut models, force)
        .await?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!("models attempted: {}", summary.attempted);
        println!("models cached: {}", summary.cached);
        println!("web search supported: {}", summary.supported);
        println!("web search unsupported: {}", summary.unsupported);
        println!("probes failed: {}", summary.failed);
        for capability in summary.results {
            let status = if capability.error.is_some() {
                "probe-failed"
            } else if capability.supported {
                "supported"
            } else {
                "unsupported"
            };
            println!("{}: {} ({})", capability.model, status, capability.evidence);
        }
    }
    Ok(())
}
