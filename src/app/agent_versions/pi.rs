//! Pi's official installer owns a stable script and switches the release
//! that script starts by replacing install/current-version.

use std::path::Path;

use anyhow::{Context, ensure};

use super::{AgentCliInfo, LatestSource, LocalState, RELEASE_TIMEOUT, Updater, read_small_text};
use crate::platform::agent_cli::{find_command, is_executable_file, real_executable};

const MARKER_LIMIT: u64 = 16 * 1024;
const VERSION_LIMIT: u64 = 256;
const LATEST_URL: &str = "https://pi.dev/api/latest-version";

/// Only a marker next to the resolved launcher can establish ownership.
/// PI_MANAGED_INSTALL_ROOT can be inherited from a different installation.
pub(super) fn inspect(bin: &Path, real: &Path) -> Option<LocalState> {
    let directory = real.parent()?;
    if !directory.ends_with("bin") || real.file_stem()? != "pi" {
        return None;
    }
    let install = directory.parent()?.join("install");
    let marker = install.join("managed-install.json");
    if !marker.is_file() {
        return None;
    }

    let mut info = AgentCliInfo::default();
    let release = verify_marker(&marker, bin, real).and_then(|()| {
        // A broken release still has a known launcher. Never run it to
        // replace a missing version or reuse a cached version of the script.
        info.path = Some(bin.to_string_lossy().into_owned());
        let root = install
            .canonicalize()
            .context("cannot resolve Pi install root")?;
        let version = active_version(&root, real)?;
        Ok((root, version))
    });
    let updater = match release {
        Ok((root, version)) => {
            let updater = Updater {
                via: "self",
                program: bin.to_path_buf(),
                args: vec!["update".to_owned()],
                latest: LatestSource::ManagedPi { root },
                blocked: None,
            };
            info.version = Some(version);
            info.via = Some(updater.via.to_owned());
            info.command = Some(updater.display_command());
            Some(updater)
        }
        Err(error) => {
            info.error = Some(format!("Pi installer: {error:#}"));
            None
        }
    };
    Some(LocalState { info, updater })
}

/// The updater can remove a launcher or replace a link. Never run a
/// different CLI found later on PATH to verify this installation.
pub(super) fn after_upgrade(bin: &Path, expected_root: &Path) -> anyhow::Result<AgentCliInfo> {
    ensure!(
        find_command("pi").as_deref() == Some(bin),
        "Pi installation changed or became unavailable after upgrade"
    );
    let state =
        inspect(bin, &real_executable(bin)).context("Pi installation changed after upgrade")?;
    let Some(Updater {
        latest: LatestSource::ManagedPi { root },
        ..
    }) = state.updater
    else {
        let reason = state
            .info
            .error
            .as_deref()
            .unwrap_or("unknown installation");
        anyhow::bail!("could not verify Pi after upgrade: {reason}");
    };
    ensure!(
        root == expected_root,
        "Pi installation changed after upgrade"
    );
    Ok(state.info)
}

fn verify_marker(marker: &Path, bin: &Path, real: &Path) -> anyhow::Result<()> {
    let text = read_small_text(marker, MARKER_LIMIT).context("cannot read managed-install.json")?;
    let manifest: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .context("invalid managed-install.json")?;
    ensure!(
        manifest["kind"] == "pi-managed-install"
            && manifest["schemaVersion"] == 1
            && manifest["layout"] == "releases-v1",
        "unrecognized managed-install.json"
    );
    if let Some(entry) = manifest.get("entrypoint") {
        let recorded = Path::new(
            entry["path"]
                .as_str()
                .context("missing Pi entrypoint path")?,
        );
        ensure!(
            recorded == bin || recorded == real,
            "managed-install.json names a different launcher"
        );
    }
    Ok(())
}

fn active_version(install: &Path, real: &Path) -> anyhow::Result<String> {
    let current = read_small_text(&install.join("current-version"), VERSION_LIMIT)
        .context("cannot read current-version")?;
    let version = current.trim();
    semver::Version::parse(version).context("invalid current-version")?;
    // Resolve the npm link, but keep the version directory literal so a
    // link to an older release cannot certify the selected version.
    let release = install.join("releases").join(version);
    let entry = release
        .join("node_modules")
        .join(".bin")
        .join(real.file_name().context("missing Pi launcher name")?)
        .canonicalize()
        .with_context(|| format!("release {version} is missing its launcher"))?;
    ensure!(
        entry.starts_with(&release),
        "launcher points outside release {version}"
    );
    ensure!(
        is_executable_file(&entry),
        "release {version} has no executable launcher"
    );
    Ok(version.to_owned())
}

/// Only the explicit version check and upgrade flows ask Pi's release
/// service. The installer can publish on a different schedule from npm.
pub(super) async fn latest() -> anyhow::Result<String> {
    ensure!(
        std::env::var_os("PI_OFFLINE").is_none_or(|value| value.is_empty()),
        "Pi version check disabled by PI_OFFLINE"
    );
    let response = reqwest::Client::builder()
        .timeout(RELEASE_TIMEOUT)
        .build()?
        .get(LATEST_URL)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .context("query Pi releases")?
        .error_for_status()
        .context("query Pi releases")?;
    let bytes =
        crate::plugin_host::market::read_bounded_response(response, 64 * 1024, "Pi release")
            .await?;
    let release: serde_json::Value = serde_json::from_slice(&bytes).context("read Pi release")?;
    let version = release["version"]
        .as_str()
        .context("Pi names no latest version")?
        .trim();
    semver::Version::parse(version).context("invalid Pi release version")?;
    Ok(version.to_owned())
}
