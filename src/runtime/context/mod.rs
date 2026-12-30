mod body;
pub mod checkpoint;
pub(crate) mod client_tools;
pub mod engine;
mod fingerprint;
pub mod guidance;
mod store;
pub mod tools;
pub mod types;

use std::path::PathBuf;

use anyhow::{Context, Result};

pub use engine::{ContextEngine, ToolExecution};
pub(crate) use store::TurnSample;
pub use types::{
    CacheStats, ContextStats, ContextStatus, SessionStats, SessionSummary, StatsTotals, Tier,
    TierCounts, TurnView,
};

pub const DATABASE_ENV: &str = "CODEX_MIXIN_CONTEXT_DB";

/// Capture the installed key set before listener startup rewrites the bind
/// address or syncs client credentials. New databases have no legacy rows.
pub fn upgrade_gateway_archive() -> Result<()> {
    let archive = database_path()?;
    if archive.try_exists()? {
        let grant = crate::config::devices::history::legacy_key(&archive)?;
        store::Store::open(&archive)?.bind_legacy_gateway(
            grant
                .as_ref()
                .map(|(owner, since)| (owner.as_str(), *since)),
        )?;
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("ambiguous response id. Resend the full conversation without previous_response_id")]
pub(crate) struct AmbiguousResponseId;

/// Resolves the context database path next to the gateway configuration.
pub fn database_path() -> Result<PathBuf> {
    database_path_with(|name| std::env::var(name).ok())
}

/// Resolves the database path through a caller-provided environment lookup so
/// the server reuses its own lookup and tests can redirect the database
/// without touching the process environment.
pub fn database_path_with(env_lookup: impl Fn(&str) -> Option<String>) -> Result<PathBuf> {
    if let Some(path) = env_lookup(DATABASE_ENV).filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let config_path = crate::config::stored_config_path();
    let parent = config_path
        .parent()
        .context("gateway configuration path has no parent directory")?;
    Ok(parent.join("context.db"))
}
