use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use codex_mixin::application::routing::route_reference_issues;
use codex_mixin::config::{
    GatewayConfig, StoredGatewayConfig, load_stored_config, stored_config_path,
};
use console::style;
use serde::Serialize;

mod codex;
mod desktop;
mod gateway;
mod log;
mod providers;
mod repair;
mod report;

use codex::{check_codex_engine, check_codex_integration};
use desktop::check_desktop_apps;
use gateway::{LiveGateway, check_gateway_models, check_gateway_runtime};
use log::check_gateway_log;
use providers::check_doctor_providers;
use repair::apply_doctor_fixes;
use report::print_doctor_report;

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
/// application order: gateway state first, then managed config, apps last.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum DoctorFix {
    CleanStaleGatewayMetadata,
    StartGateway,
    FixConfigPermissions,
    SyncGatewayBaseUrl,
    RefreshCodexCatalog,
    RestartChatGptApp,
    RestartCodexApp,
}

impl DoctorFix {
    /// Restarting a desktop app can kill in-flight user sessions, so it is
    /// only applied when the user explicitly passes `--restart-apps`.
    fn requires_restart_opt_in(self) -> bool {
        self.desktop_app().is_some()
    }

    /// Fix that restarts a Codex desktop app named by the platform adapter.
    fn restart_desktop_app(app: &str) -> Option<Self> {
        [Self::RestartChatGptApp, Self::RestartCodexApp]
            .into_iter()
            .find(|fix| fix.desktop_app() == Some(app))
    }

    fn desktop_app(self) -> Option<&'static str> {
        match self {
            Self::RestartChatGptApp => Some("ChatGPT"),
            Self::RestartCodexApp => Some("Codex"),
            _ => None,
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::CleanStaleGatewayMetadata => "Remove stale gateway runtime metadata",
            Self::StartGateway => "Start the gateway daemon",
            Self::FixConfigPermissions => "Tighten config file permissions to 600",
            Self::SyncGatewayBaseUrl => "Sync the managed client gateway base_url",
            Self::RefreshCodexCatalog => "Regenerate the managed client model catalog",
            Self::RestartChatGptApp => "Restart the ChatGPT app to load the new config",
            Self::RestartCodexApp => "Restart the Codex app to load the new config",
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
    codex_engine_timeout: Duration,
    check_providers: bool,
    probe_providers_live: bool,
    check_codex_engine: bool,
}

impl DoctorCheckOptions {
    fn for_run(quick: bool) -> Self {
        if quick {
            Self {
                provider_timeout: Duration::from_secs(2),
                codex_engine_timeout: Duration::from_secs(3),
                check_providers: true,
                probe_providers_live: false,
                check_codex_engine: false,
            }
        } else {
            Self {
                provider_timeout: Duration::from_secs(8),
                codex_engine_timeout: Duration::from_secs(15),
                check_providers: true,
                probe_providers_live: true,
                check_codex_engine: true,
            }
        }
    }

    fn for_repair_planning(self) -> Self {
        Self {
            check_providers: false,
            probe_providers_live: false,
            check_codex_engine: false,
            ..self
        }
    }
}

pub(in crate::cli) async fn doctor(
    json_output: bool,
    fix: bool,
    restart_apps: bool,
    quick: bool,
) -> anyhow::Result<()> {
    let options = DoctorCheckOptions::for_run(quick);
    let mut repairs = Vec::new();
    if fix {
        // Provider discovery and app-server probing never produce repair actions.
        // Skip them while planning, then run them once after repairs for the final report.
        let planning_report = run_doctor_checks(options.for_repair_planning()).await?;
        let planned = planned_fixes(&planning_report.checks);
        let (skipped, applicable): (Vec<DoctorFix>, Vec<DoctorFix>) = planned
            .into_iter()
            .partition(|fix| fix.requires_restart_opt_in() && !restart_apps);
        if !skipped.is_empty() && !json_output {
            println!(
                "auto-fix: skipped {} app restart(s); they interrupt live sessions (pass --fix --restart-apps to apply)",
                skipped.len()
            );
        }
        if applicable.is_empty() {
            if !json_output {
                println!("auto-fix: nothing safe to repair");
            }
        } else {
            repairs = apply_doctor_fixes(&applicable).await;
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
    let mut gateway_model_ids = None;
    if let Some(live) = &live {
        let (check, ids) = check_gateway_models(live.bind, gateway_api_key.as_deref()).await;
        checks.push(check);
        gateway_model_ids = ids;
    }

    checks.push(check_connected_clients());

    let (integration_checks, managed) = check_codex_integration(
        live.as_ref(),
        gateway_model_ids.as_deref(),
        gateway_api_key.as_deref(),
    );
    checks.extend(integration_checks);

    if let Some(managed) = &managed {
        if options.check_codex_engine {
            checks.push(check_codex_engine(managed, options.codex_engine_timeout).await);
        }
        checks.extend(check_desktop_apps(&managed.config_path));
    }

    checks.push(check_gateway_log());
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
    let (connected, errors) = crate::cli::commands::connect::agents::connected_agent_summary();
    if !errors.is_empty() {
        let summary = if connected.is_empty() {
            format!("{} agent config check(s) failed to read", errors.len())
        } else {
            format!(
                "{} connected agent(s) ({}); {} check(s) failed to read",
                connected.len(),
                connected.join(", "),
                errors.len()
            )
        };
        return DoctorCheck::new(
            "connected_agents",
            "Connected agents",
            DoctorStatus::Warning,
            summary,
        )
        .detail(errors.join("; "));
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
