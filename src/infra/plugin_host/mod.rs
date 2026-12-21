//! Infrastructure host for Mixin native plugins: isolated storage, encrypted
//! per-plugin secrets, official market downloads, declarative rule compiler,
//! and multiplexed Node.js stdio sidecar pool.

pub(crate) mod account_checkins;
pub mod declarative;
pub(crate) mod extensions;
pub mod market;
mod node_runtime;
pub(crate) mod reports;
pub mod sidecar;
pub(crate) mod source;
pub mod store;
pub(crate) mod toasts;
pub mod tools;

use std::sync::LazyLock;

pub use declarative::{CompiledDeclarative, render_declarative_view};
pub use market::{
    DEFAULT_MARKET_URL, copy_local_plugin_dir, download_and_extract_bundle, fetch_market_index,
    market_url, set_market_url, sha256_hex, validate_market_url,
};
pub(crate) use node_runtime::{ensure_plugin_node, plugin_node};
pub use sidecar::SidecarPool;
pub use store::{
    InstalledPluginRecord, LoadedPlugin, PluginRegistryState, TargetTelemetryStats, TelemetryStore,
    build_declarative_health_update, clear_plugin_health, consume_probe_budget, data_dir,
    effective_settings, ensure_redaction_key, installed_dir, load_health_records,
    load_installed_plugins, load_manifest, load_plugin, load_plugin_secrets, load_state,
    load_telemetry, lock_state, mutate_state, now_ms, probe_budget_usage, read_health_generation,
    read_pipeline_generation, record_redaction_counters, record_telemetry, remove_plugin_secrets,
    root, save_state, touch_health_generation, touch_pipeline_generation, update_plugin_secrets,
    upsert_health_records,
};

pub static SHARED_SIDECAR_POOL: LazyLock<SidecarPool> = LazyLock::new(SidecarPool::default);
