//! Infrastructure host for Mixin native plugins: isolated storage, encrypted
//! per-plugin secrets, official market downloads, declarative rule compiler,
//! and multiplexed Node.js stdio sidecar pool.

pub mod declarative;
pub mod market;
pub mod sidecar;
pub mod store;

use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;

pub use declarative::{CompiledDeclarative, render_declarative_view};
pub use market::{
    DEFAULT_MARKET_URL, copy_local_plugin_dir, download_and_extract_bundle, fetch_market_index,
    market_url, set_market_url, sha256_hex, validate_market_url,
};
pub use sidecar::SidecarPool;
pub use store::{
    InstalledPluginRecord, LoadedPlugin, PluginRegistryState, TargetTelemetryStats, TelemetryStore,
    build_declarative_health_update, clear_plugin_health, consume_probe_budget, data_dir,
    effective_settings, ensure_redaction_key, installed_dir, load_health_records,
    load_installed_plugins, load_manifest, load_plugin, load_plugin_secrets, load_state,
    load_telemetry, now_ms, probe_budget_usage, read_health_generation, read_pipeline_generation,
    record_redaction_counters, record_telemetry, remove_plugin_secrets, root, save_state,
    touch_health_generation, touch_pipeline_generation, update_plugin_secrets,
    upsert_health_records,
};

pub static SHARED_SIDECAR_POOL: LazyLock<SidecarPool> = LazyLock::new(SidecarPool::default);

pub(crate) async fn plugin_node() -> Option<(PathBuf, String)> {
    let executable = std::env::current_exe().ok();
    let bundled = executable
        .as_deref()
        .and_then(std::path::Path::parent)
        .map(|dir| {
            dir.join("node-runtime")
                .join(crate::platform::executable_file_name("node"))
        })
        .filter(|path| path.is_file());
    for node in bundled
        .into_iter()
        .chain(crate::platform::agent_cli::find_command("node"))
    {
        let mut command = tokio::process::Command::new(&node);
        crate::platform::prepare_background_tokio_command(&mut command);
        crate::platform::apply_safe_plugin_env(&mut command);
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            command.kill_on_drop(true).arg("--version").output(),
        )
        .await;
        if let Ok(Ok(output)) = result
            && output.status.success()
            && let Ok(version) = std::str::from_utf8(&output.stdout)
            && let Some(version_number) = version.trim().strip_prefix('v')
            && let Ok(parsed) = semver::Version::parse(version_number)
            && parsed.major >= 18
        {
            return Some((node, version.trim().to_owned()));
        }
    }
    None
}
