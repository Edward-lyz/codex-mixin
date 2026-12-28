//! CLI subcommands grouped by the workflow each one serves.
//!
//! Shell infrastructure (`args`, `interface`, `metadata`, `runtime`) stays in
//! the parent module. Everything that implements a `codex-mixin` command lives
//! here, so command module names never collide with library module names.

pub(crate) mod benchmark_proxy;
pub(crate) mod connect;
pub(crate) mod context;
pub(crate) mod doctor;
pub(crate) mod maintenance;
pub(crate) mod native_plugin;
pub(crate) mod plugin;
pub(crate) mod providers;
pub(crate) mod remote;
pub(crate) mod report_hook;
pub(crate) mod service;
pub(crate) mod settings;
pub(crate) mod status;
pub(crate) mod update;

/// Read-only control-plane commands can inspect a system before its first
/// provider is configured. The gateway builder remains strict for startup
/// and all request execution. Confirm an empty inventory using the same
/// effective configuration and local login projection as `providers list`;
/// other configuration errors remain errors.
fn gateway_config_for_inspection() -> anyhow::Result<Option<codex_mixin::config::GatewayConfig>> {
    use codex_mixin::config::{GatewayConfig, effective_stored_config};
    match GatewayConfig::from_stored_config() {
        Ok(config) => Ok(Some(config)),
        Err(error) => {
            let stored = effective_stored_config()?;
            let providers =
                codex_mixin::application::provider::runtime_providers(stored.providers)?;
            if providers.is_empty() {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}
