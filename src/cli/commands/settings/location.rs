//! CLI contract for inspecting and switching the state directory.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, ensure};
use codex_mixin::application::location::{Relocation, location_source};
use codex_mixin::{config, platform};
use serde_json::json;

use crate::cli::commands::{connect, service, status};
use crate::cli::runtime;

pub(in crate::cli) fn show(json_output: bool) -> anyhow::Result<()> {
    let state = std::path::absolute(runtime::state_dir())?;
    let offline = location_source() == "saved" && !state.join(".mixin-state").is_file();
    if json_output {
        println!(
            "{}",
            json!({
                "state": state, "config": std::path::absolute(config::stored_config_path())?,
                "default": platform::default_mixin_home(), "source": location_source(), "offline": offline,
            })
        );
    } else {
        println!(
            "{} ({}{})",
            state.display(),
            location_source(),
            if offline { ", offline" } else { "" }
        );
    }
    Ok(())
}

pub(in crate::cli) async fn relocate(
    path: Option<PathBuf>,
    dry_run: bool,
    json_output: bool,
) -> anyhow::Result<()> {
    let clients = [
        connect::pi::resolve_pi_agent_dir(None)?.join("models.json"),
        connect::opencode::resolve_opencode_config_path(None)?,
        connect::codex::codex_home_path(),
    ];
    let (plan, clients) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let plan = Relocation::plan(path, dry_run)?;
        // Check before pausing the gateway, then re-read under the source locks.
        plan.client_changes(&clients)?;
        Ok((plan, clients))
    })
    .await??;
    if !dry_run {
        let plan = Arc::new(plan);
        switch(Arc::clone(&plan), clients).await?;
        if json_output {
            println!("{}", serde_json::to_string(&*plan)?);
        } else if plan.recover_default {
            println!(
                "Using the recovery copy at {}; offline data was not copied.",
                plan.destination.display()
            );
        } else {
            println!(
                "Using {}; recovery copy: {}",
                plan.destination.display(),
                plan.source.display()
            );
        }
    } else if json_output {
        println!("{}", serde_json::to_string(&plan)?);
    } else {
        println!(
            "{} -> {} ({} bytes; dry run)",
            plan.source.display(),
            plan.destination.display(),
            plan.bytes
        );
    }
    Ok(())
}

async fn switch(plan: Arc<Relocation>, clients: [PathBuf; 3]) -> anyhow::Result<()> {
    let installed = service::autostart_enabled().await?;
    let mut running = None;
    if !plan.recover_default
        && (runtime::load_runtime_metadata()?.is_some()
            || runtime::load_daemon_metadata()?.is_some())
    {
        let config = config::GatewayConfig::from_stored_config()?;
        let snapshot = status::gateway_snapshot(&config).await?;
        running = snapshot.process_alive().then_some(snapshot.bind);
        ensure!(
            running.is_none()
                || (snapshot.healthy() && snapshot.activity["active_requests"].as_u64() == Some(0)),
            "gateway is busy or not responding; retry when idle"
        );
        ensure!(
            running.is_none() || snapshot.daemon_running() || installed,
            "stop the foreground gateway before relocating"
        );
    }
    if installed || running.is_some() {
        crate::cli::progress_step("Pausing the gateway for relocation");
        service::stop_managed(true).await?;
    }
    crate::cli::progress_step(if plan.recover_default {
        "Using the default recovery copy; offline changes are not included"
    } else {
        "Copying and verifying private state"
    });
    let copy = Arc::clone(&plan);
    let result = tokio::task::spawn_blocking(move || copy.publish(&clients))
        .await
        .context("join state relocation")
        .and_then(|result| result);
    let changes = match result {
        Ok(changes) => changes,
        Err(error) => {
            service::restore_location(installed, running)
                .await
                .with_context(|| {
                    format!("relocation failed: {error:#}; could not resume the old gateway")
                })?;
            return Err(error);
        }
    };
    if let Err(error) = service::restore_location(installed, running).await {
        service::stop_managed(true).await.with_context(|| {
            format!("new gateway failed: {error:#}; could not stop it for rollback")
        })?;
        let rollback = Arc::clone(&plan);
        let recovery =
            tokio::task::spawn_blocking(move || rollback.rollback_restart(changes)).await?;
        service::restore_location(installed, running)
            .await
            .with_context(|| {
                format!("new gateway failed: {error:#}; could not resume the old gateway")
            })?;
        if let Some(path) = recovery? {
            return Err(error.context(format!(
                "gateway relocation rolled back; new gateway data retained at {}",
                path.display()
            )));
        }
        return Err(error.context("gateway relocation rolled back"));
    }
    Ok(())
}
