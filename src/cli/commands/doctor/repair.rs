use codex_mixin::config::GatewayConfig;
use codex_mixin::config::stored_config_path;

use crate::cli::commands::doctor::{DoctorFix, RepairOutcome};
use crate::cli::commands::service::start_daemon;
use crate::cli::runtime::{
    delete_daemon_metadata, delete_runtime_metadata, load_daemon_metadata, load_runtime_metadata,
    pid_is_running,
};

pub(super) async fn apply_doctor_fixes(
    fixes: &[DoctorFix],
    json_output: bool,
) -> Vec<RepairOutcome> {
    let mut outcomes = Vec::new();
    for &fix in fixes {
        if !json_output {
            println!("auto-fix: {} ...", fix.description());
        }
        let result = apply_doctor_fix(fix, json_output).await;
        let (ok, message) = match result {
            Ok(message) => (true, message),
            Err(error) => (false, format!("{error:#}")),
        };
        if !json_output {
            println!(
                "auto-fix: {} => {}",
                fix.description(),
                if ok { &message } else { "failed" }
            );
        }
        outcomes.push(RepairOutcome {
            fix,
            description: fix.description().to_owned(),
            ok,
            message,
        });
    }
    outcomes
}

async fn apply_doctor_fix(fix: DoctorFix, quiet: bool) -> anyhow::Result<String> {
    match fix {
        DoctorFix::CleanStaleGatewayMetadata => {
            let mut removed = Vec::new();
            if let Some(runtime) = load_runtime_metadata()?
                && !pid_is_running(runtime.pid)?
            {
                delete_runtime_metadata()?;
                removed.push("runtime.json");
            }
            if let Some(daemon) = load_daemon_metadata()?
                && !pid_is_running(daemon.pid)?
            {
                delete_daemon_metadata()?;
                removed.push("daemon.json");
            }
            if removed.is_empty() {
                Ok("no stale runtime metadata to remove".to_owned())
            } else {
                Ok(format!("removed {}", removed.join(", ")))
            }
        }
        DoctorFix::StartGateway => {
            let config = GatewayConfig::from_stored_config()?;
            tokio::task::spawn_blocking(move || start_daemon(None, None, &config, quiet)).await??;
            let bind = load_runtime_metadata()?
                .map(|runtime| runtime.bind.to_string())
                .unwrap_or_else(|| "unknown".to_owned());
            Ok(format!("gateway started on {bind}"))
        }
        DoctorFix::FixConfigPermissions => {
            let path = stored_config_path();
            codex_mixin::platform::restrict_owner_only_file(&path)?;
            Ok(format!("owner-only access applied to {}", path.display()))
        }
    }
}
