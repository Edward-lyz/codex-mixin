use std::path::PathBuf;
use std::process::{Command, Output};

use anyhow::{Context, bail};

use super::definition::{
    render_systemd_unit, systemd_active_state, systemd_enabled_state, systemd_matches_profile,
    systemd_unit_name,
};
use super::{StartupServiceSpec, StartupServiceStatus};

pub(super) const SUPPORTED: bool = true;

fn unit_path() -> anyhow::Result<PathBuf> {
    let config_dir = match std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => crate::home_dir_required()?.join(".config"),
    };
    Ok(config_dir.join("systemd/user").join(systemd_unit_name()?))
}

fn systemctl_command(args: &[&str]) -> Command {
    let mut command = Command::new("systemctl");
    command.arg("--user").args(args).env("SYSTEMD_COLORS", "0");
    command
}

fn systemctl(args: &[&str]) -> anyhow::Result<Output> {
    systemctl_command(args)
        .output()
        .context("run systemctl --user")
}

pub(super) fn valid_mutation(
    program: &std::ffi::OsStr,
    args: &[std::ffi::OsString],
) -> anyhow::Result<bool> {
    let unit = systemd_unit_name()?;
    Ok(program == "systemctl"
        && match args {
            [user, op] => user == "--user" && op == "daemon-reload",
            [user, op, name] => {
                user == "--user"
                    && matches!(op.to_str(), Some("enable" | "start" | "stop"))
                    && name == unit.as_str()
            }
            [user, op, now, name] => {
                user == "--user" && op == "disable" && now == "--now" && name == unit.as_str()
            }
            _ => false,
        })
}

fn checked(args: &[&str]) -> anyhow::Result<()> {
    let output = super::operation::run_command(systemctl_command(args))?;
    if output.status.success() {
        return Ok(());
    }
    bail!(
        "systemctl --user {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

fn state(query: &str, classify: fn(&str) -> Option<bool>) -> anyhow::Result<bool> {
    let output = systemctl(&[query, &systemd_unit_name()?])?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    classify(&stdout).with_context(|| {
        format!(
            "systemctl --user {query} returned an unknown state: {} {}",
            stdout.trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
    })
}

pub(super) fn status(spec: &StartupServiceSpec<'_>) -> anyhow::Result<StartupServiceStatus> {
    let path = unit_path()?;
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StartupServiceStatus::default());
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let enabled = state("is-enabled", systemd_enabled_state)?;
    let loaded = state("is-active", systemd_active_state)?;
    // A unit the user disabled with systemctl means autostart is off.
    Ok(StartupServiceStatus {
        installed: enabled,
        current: enabled && content == render_systemd_unit(spec)?,
        loaded,
    })
}

pub(super) fn matches_gateway(
    spec: &StartupServiceSpec<'_>,
    pid: Option<u32>,
) -> anyhow::Result<bool> {
    let content = match std::fs::read_to_string(unit_path()?) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !systemd_matches_profile(&content, spec)? || !state("is-enabled", systemd_enabled_state)? {
        return Ok(false);
    }
    let Some(pid) = pid else {
        return Ok(true);
    };
    let output = systemctl(&[
        "show",
        &systemd_unit_name()?,
        "--property=MainPID",
        "--value",
    ])?;
    Ok(output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<u32>()
            .ok()
            == Some(pid))
}

pub(super) fn install(spec: &StartupServiceSpec<'_>) -> anyhow::Result<()> {
    let path = unit_path()?;
    let parent = path.parent().context("systemd unit path has no parent")?;
    std::fs::create_dir_all(parent).context("create systemd user unit directory")?;
    let temporary = path.with_extension("service.tmp");
    std::fs::write(&temporary, render_systemd_unit(spec)?).context("write gateway systemd unit")?;
    std::fs::rename(&temporary, &path).context("replace gateway systemd unit")?;
    checked(&["daemon-reload"])?;
    // Register for login without starting; starting is a separate intent.
    checked(&["enable", &systemd_unit_name()?])
}

pub(super) fn start() -> anyhow::Result<()> {
    checked(&["start", &systemd_unit_name()?])
}

pub(super) fn stop() -> anyhow::Result<()> {
    let path = unit_path()?;
    if !path.try_exists().context("inspect systemd user unit")? {
        return Ok(());
    }
    checked(&["stop", &systemd_unit_name()?])
}

pub(super) fn remove() -> anyhow::Result<()> {
    let path = unit_path()?;
    if !path.try_exists().context("inspect systemd user unit")? {
        return Ok(());
    }
    checked(&["disable", "--now", &systemd_unit_name()?])?;
    std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    checked(&["daemon-reload"])
}
