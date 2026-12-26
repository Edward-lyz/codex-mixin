use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use codex_mixin::application::routing::route_reference_issues;
use codex_mixin::config::{
    GatewayConfig, StoredGatewayConfig, load_stored_config, stored_config_path,
};
use console::style;
use serde::Serialize;

mod gateway;
mod log;
mod providers;
mod repair;
mod report;
mod upstream_tls;

use gateway::{check_gateway_models, check_gateway_runtime};
use log::check_gateway_log;
use providers::check_doctor_providers;
use repair::apply_doctor_fixes;
use report::print_doctor_report;
use upstream_tls::check_upstream_tls_trust;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DoctorStatus {
    Ok,
    Warning,
    Error,
}

impl DoctorStatus {
    fn icon(self) -> console::StyledObject<&'static str> {
        match self {
            Self::Ok => style("✓").green().bold(),
            Self::Warning => style("⚠").yellow().bold(),
            Self::Error => style("✗").red().bold(),
        }
    }
}

/// Automatic repairs that `doctor --fix` can apply. Variant order equals
/// application order: stale state first, then starting the gateway and
/// tightening file permissions.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum DoctorFix {
    CleanStaleGatewayMetadata,
    StartGateway,
    FixConfigPermissions,
}

impl DoctorFix {
    fn description(self) -> &'static str {
        match self {
            Self::CleanStaleGatewayMetadata => "Remove stale gateway runtime metadata",
            Self::StartGateway => "Start the gateway daemon",
            Self::FixConfigPermissions => "Tighten config file permissions to 600",
        }
    }
}

#[derive(Debug, Serialize)]
struct DoctorCheck {
    id: String,
    name: String,
    status: DoctorStatus,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix_hint: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    auto_fixes: Vec<DoctorFix>,
}

impl DoctorCheck {
    fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        status: DoctorStatus,
        message: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            status,
            message: message.into(),
            detail: None,
            fix_hint: None,
            auto_fixes: Vec::new(),
        }
    }

    fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    fn hint(mut self, hint: impl Into<String>) -> Self {
        self.fix_hint = Some(hint.into());
        self
    }

    fn fix(mut self, fix: DoctorFix) -> Self {
        self.auto_fixes.push(fix);
        self
    }
}

#[derive(Debug, Serialize)]
struct DoctorProviderCheck {
    provider_id: String,
    display_name: String,
    enabled: bool,
    protocol: String,
    status: DoctorStatus,
    selected_model_count: usize,
    routable_model_count: usize,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    paid_inference_performed: bool,
}

#[derive(Debug, Serialize)]
struct DoctorSummary {
    ok: usize,
    warnings: usize,
    errors: usize,
}

#[derive(Debug, Serialize)]
struct RepairOutcome {
    fix: DoctorFix,
    description: String,
    ok: bool,
    message: String,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    ok: bool,
    generated_at_ms: u64,
    config_path: String,
    checks: Vec<DoctorCheck>,
    providers: Vec<DoctorProviderCheck>,
    summary: DoctorSummary,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    repairs: Vec<RepairOutcome>,
}

#[derive(Clone, Copy, Debug)]
struct DoctorCheckOptions {
    provider_timeout: Duration,
    check_providers: bool,
    probe_providers_live: bool,
}

impl DoctorCheckOptions {
    fn for_run(quick: bool) -> Self {
        if quick {
            Self {
                provider_timeout: Duration::from_secs(2),
                check_providers: true,
                probe_providers_live: false,
            }
        } else {
            Self {
                provider_timeout: Duration::from_secs(8),
                check_providers: true,
                probe_providers_live: true,
            }
        }
    }

    fn for_repair_planning(self) -> Self {
        Self {
            check_providers: false,
            probe_providers_live: false,
            ..self
        }
    }
}

pub(in crate::cli) async fn doctor(
    json_output: bool,
    fix: bool,
    _restart_apps: bool,
    quick: bool,
) -> anyhow::Result<()> {
    let options = DoctorCheckOptions::for_run(quick);
    let mut repairs = Vec::new();
    if fix {
        // Provider probes never produce repair actions. Skip them while
        // planning, then run them once after repairs for the final report.
        let planning_report = run_doctor_checks(options.for_repair_planning()).await?;
        let applicable = planned_fixes(&planning_report.checks);
        if applicable.is_empty() {
            if !json_output {
                println!("auto-fix: nothing safe to repair");
            }
        } else {
            repairs = apply_doctor_fixes(&applicable, json_output).await;
        }
    }
    let mut report = run_doctor_checks(options).await?;
    report.repairs = repairs;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_doctor_report(&report, fix);
    }
    Ok(())
}

async fn run_doctor_checks(options: DoctorCheckOptions) -> anyhow::Result<DoctorReport> {
    let path = stored_config_path();
    let mut checks = Vec::new();
    let stored = match load_stored_config() {
        Ok(Some(config)) => {
            checks.push(
                DoctorCheck::new(
                    "stored_config",
                    "Provider config",
                    DoctorStatus::Ok,
                    format!("loaded {} provider(s)", config.providers.len()),
                )
                .detail(path.display().to_string()),
            );
            Some(config)
        }
        Ok(None) => {
            checks.push(
                DoctorCheck::new(
                    "stored_config",
                    "Provider config",
                    DoctorStatus::Error,
                    "config file is missing; add a provider first",
                )
                .detail(path.display().to_string()),
            );
            None
        }
        Err(error) => {
            checks.push(
                DoctorCheck::new(
                    "stored_config",
                    "Provider config",
                    DoctorStatus::Error,
                    "config file could not be read or parsed",
                )
                .detail(format!("{error:#}")),
            );
            None
        }
    };

    if path.exists() {
        checks.push(check_config_permissions(&path));
    }

    if stored.is_some() {
        match GatewayConfig::from_stored_config() {
            Ok(config) => checks.push(DoctorCheck::new(
                "runtime_config",
                "Runtime config",
                DoctorStatus::Ok,
                format!(
                    "{} provider(s), bind {}, runtime env overrides disabled",
                    config.providers.len(),
                    config.bind
                ),
            )),
            Err(error) => checks.push(
                DoctorCheck::new(
                    "runtime_config",
                    "Runtime config",
                    DoctorStatus::Error,
                    "config structure, provider routing, or fusion references failed validation",
                )
                .detail(format!("{error:#}")),
            ),
        }
        if let Some(stored) = stored.as_ref() {
            checks.push(check_model_routes(stored));
        }
    }

    let provider_task = if options.check_providers {
        stored.as_ref().map(|config| {
            let providers = config.providers.clone();
            tokio::spawn(check_doctor_providers(
                providers,
                options.provider_timeout,
                options.probe_providers_live,
            ))
        })
    } else {
        None
    };

    let (gateway_check, live) = check_gateway_runtime().await;
    checks.push(gateway_check);

    let gateway_api_key = stored
        .as_ref()
        .and_then(|config| config.gateway_api_key.clone());
    if let Some(live) = &live {
        checks.push(check_gateway_models(live.bind, gateway_api_key.as_deref()).await);
    }

    let plugins = codex_mixin::plugin_host::root()
        .and_then(|root| codex_mixin::plugin_host::load_installed_plugins(&root));
    checks.push(match plugins {
        Ok(rows) => {
            let stable = rows
                .iter()
                .filter(|p| p.manifest.schema_version == 2 && p.record.activation.is_some())
                .count();
            DoctorCheck::new(
                "plugin_contract",
                "Plugin contracts",
                DoctorStatus::Ok,
                format!("{stable} negotiated; {} experimental", rows.len() - stable),
            )
        }
        Err(_) => DoctorCheck::new(
            "plugin_contract",
            "Plugin contracts",
            DoctorStatus::Error,
            "Cannot load the plugin registry or a required policy",
        )
        .hint("Run plugin status and verify the installed manifests."),
    });
    checks.push(check_connected_clients());
    // Both checks read the gateway log and the OS proxy settings, which
    // blocks on file and platform I/O; keep that off the async doctor path.
    checks.push(tokio::task::spawn_blocking(check_gateway_log).await?);
    let upstream_providers = stored
        .as_ref()
        .map(|config| config.providers.clone())
        .unwrap_or_default();
    checks.push(
        tokio::task::spawn_blocking(move || check_upstream_tls_trust(&upstream_providers)).await?,
    );
    let providers = match provider_task {
        Some(task) => task.await??,
        None => Vec::new(),
    };

    let ok = checks
        .iter()
        .filter(|check| check.status == DoctorStatus::Ok)
        .count()
        + providers
            .iter()
            .filter(|check| check.status == DoctorStatus::Ok)
            .count();
    let warnings = checks
        .iter()
        .filter(|check| check.status == DoctorStatus::Warning)
        .count()
        + providers
            .iter()
            .filter(|check| check.status == DoctorStatus::Warning)
            .count();
    let errors = checks
        .iter()
        .filter(|check| check.status == DoctorStatus::Error)
        .count()
        + providers
            .iter()
            .filter(|check| check.status == DoctorStatus::Error)
            .count();
    Ok(DoctorReport {
        ok: errors == 0,
        generated_at_ms: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64,
        config_path: path.display().to_string(),
        checks,
        providers,
        summary: DoctorSummary {
            ok,
            warnings,
            errors,
        },
        repairs: Vec::new(),
    })
}

fn check_connected_clients() -> DoctorCheck {
    let (connected, drifted, errors) =
        crate::cli::commands::connect::agents::connected_agent_summary();
    if !errors.is_empty() || !drifted.is_empty() {
        let mut parts = Vec::new();
        if !connected.is_empty() {
            parts.push(format!(
                "{} connected ({})",
                connected.len(),
                connected.join(", ")
            ));
        }
        if !drifted.is_empty() {
            parts.push(format!(
                "{} drifted ({})",
                drifted.len(),
                drifted.join(", ")
            ));
        }
        if !errors.is_empty() {
            parts.push(format!("{} failed to read", errors.len()));
        }
        let mut check = DoctorCheck::new(
            "connected_agents",
            "Connected agents",
            DoctorStatus::Warning,
            parts.join("; "),
        );
        if !errors.is_empty() {
            check = check.detail(errors.join("; "));
        }
        if !drifted.is_empty() {
            check = check.hint("codex-mixin agent connect <id>");
        }
        return check;
    }
    if connected.is_empty() {
        DoctorCheck::new(
            "connected_agents",
            "Connected agents",
            DoctorStatus::Ok,
            "no agents are connected yet; the gateway works standalone via HTTP/API",
        )
        .hint("codex-mixin agent connect <id>")
    } else {
        DoctorCheck::new(
            "connected_agents",
            "Connected agents",
            DoctorStatus::Ok,
            format!(
                "{} connected agent(s): {}",
                connected.len(),
                connected.join(", ")
            ),
        )
    }
}

fn planned_fixes(checks: &[DoctorCheck]) -> Vec<DoctorFix> {
    let mut fixes: Vec<DoctorFix> = checks
        .iter()
        .flat_map(|check| check.auto_fixes.iter().copied())
        .collect();
    fixes.sort();
    fixes.dedup();
    fixes
}

fn check_config_permissions(path: &Path) -> DoctorCheck {
    use codex_mixin::application::diagnostic::{FilePermissionStatus, config_permissions};

    match config_permissions(path) {
        Ok(FilePermissionStatus::Private) => DoctorCheck::new(
            "config_permissions",
            "Config permissions",
            DoctorStatus::Ok,
            "owner-only access",
        ),
        Ok(FilePermissionStatus::TooOpen(mode)) => DoctorCheck::new(
            "config_permissions",
            "Config permissions",
            DoctorStatus::Warning,
            "config file is readable by accounts other than the current user",
        )
        .detail(format!(
            "current mode {:o}; recommend chmod 600 {}",
            mode,
            path.display()
        ))
        .fix(DoctorFix::FixConfigPermissions),
        Ok(FilePermissionStatus::Missing) => DoctorCheck::new(
            "config_permissions",
            "Config permissions",
            DoctorStatus::Error,
            "config file is missing",
        ),
        Err(error) => DoctorCheck::new(
            "config_permissions",
            "Config permissions",
            DoctorStatus::Error,
            "could not read config file permissions",
        )
        .detail(error.to_string()),
    }
}

fn check_model_routes(stored: &StoredGatewayConfig) -> DoctorCheck {
    let route_count = stored.fusion_profiles.len() + stored.failover_routes.len();
    match route_reference_issues(stored) {
        Ok(issues) if issues.is_empty() => DoctorCheck::new(
            "model_routes",
            "Model routes",
            DoctorStatus::Ok,
            format!("all {route_count} configured route(s) reference available models"),
        ),
        Ok(issues) => {
            let disabled = issues
                .iter()
                .filter(|issue| stored.disabled_routes.contains(&issue.model))
                .count();
            DoctorCheck::new(
                "model_routes",
                "Model routes",
                DoctorStatus::Warning,
                format!(
                    "{} route(s) reference unavailable provider models ({disabled} disabled)",
                    issues.len()
                ),
            )
            .detail(
                issues
                    .iter()
                    .map(|issue| {
                        format!(
                            "{}: missing provider model(s): {}",
                            issue.model,
                            issue.missing_models.join(", ")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .hint(
                "restore the missing models upstream or edit each route, then run `codex-mixin route enable --model <route>`",
            )
        }
        Err(error) => DoctorCheck::new(
            "model_routes",
            "Model routes",
            DoctorStatus::Error,
            "route references could not be validated",
        )
        .detail(format!("{error:#}")),
    }
}
