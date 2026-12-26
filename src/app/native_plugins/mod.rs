//! Management use cases for Mixin native plugins: official market search,
//! SHA-256 verified installation, per-plugin encrypted secret configuration,
//! fast-path provider model/quota sync, UI view rendering, and budgeted probes.

mod account_actions;
mod accounts;
mod interactive_auth;
mod negotiated_auth;
mod page;
mod page_day;
mod plan;
mod probe;
mod workbuddy_login;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, ensure};
use serde_json::{Value, json};

use crate::platform::ensure_owner_only_dir;
use crate::plugin::contract::MissingPluginAction;
use crate::plugin::extensions::Registration;
use crate::plugin::{
    ActionExecutionResult, HealthRecord, InstalledPluginSummary, MarketEntry, NativePluginStatus,
    PluginConfigView, PluginManifest, PluginModelEntry, PluginRuntimeKind, QuotaWindowRow,
    SettingFieldKind, UiView, validate_plugin_id,
};
use crate::plugin_host::extensions::Ledger;
use crate::plugin_host::{
    self, InstalledPluginRecord, LoadedPlugin, SHARED_SIDECAR_POOL, clear_plugin_health, data_dir,
    effective_settings, ensure_plugin_node, fetch_market_index, installed_dir, load_health_records,
    load_installed_plugins, load_plugin, load_plugin_secrets, load_state, load_telemetry,
    lock_state, market_url, now_ms, plugin_node, probe_budget_usage, remove_plugin_secrets,
    render_declarative_view, root, save_state, update_plugin_secrets, upsert_health_records,
};
use crate::provider::{
    ProviderDefinition, ProviderModel, ProviderModelSource, ProviderPreset, apply_discovered_models,
};

pub use crate::plugin_host::{DEFAULT_MARKET_URL, set_market_url};
pub use account_actions::{AccountActionCommand, account_action, install_account_cli};
pub use accounts::{AccountCheckinCommand, AccountCommand, manage_account};
pub use interactive_auth::{AuthInteraction, AuthOption, sign_in_account};
pub use page::{
    PageError, page, page_asset, page_list, page_options, page_panel, page_read, page_service,
};
pub use plan::{
    PlanDenial, PluginApproval, check_update, plan, plan_update, plan_update_with_source,
    source_diagnostics,
};

pub fn set_tool_http_access(
    id: &str,
    access: HttpAccess,
    daily_calls: Option<u32>,
) -> anyhow::Result<u32> {
    validate_plugin_id(id)?;
    ensure!(
        daily_calls.is_none_or(|limit| limit > 0),
        "daily tool call limit must be positive"
    );
    let root = root()?;
    let _lock = lock_state(&root)?;
    let plugin = load_plugin(&root, id)?;
    if access != HttpAccess::Off {
        ensure!(
            plugin.record.enabled
                && plugin
                    .activation()
                    .is_ok_and(|activation| activation.api.minor >= 1)
                && (plugin.allows("tool.list@1") && plugin.allows("tool.call@1")
                    || plugin.allows("search.list@1")
                        && (plugin.allows("search.query@1") || plugin.allows("search.read@1"))),
            "plugin has no enabled and granted tools or search APIs"
        );
    }
    let mut state = load_state(&root)?;
    let record = state
        .plugins
        .get_mut(id)
        .context("plugin is not installed")?;
    record.tools_http_access = access;
    if let Some(limit) = daily_calls {
        record.tools_http_daily_calls = Some(limit);
    }
    let limit = record
        .tools_http_daily_calls
        .unwrap_or(plugin_host::tools::DEFAULT_HTTP_DAILY_CALLS);
    save_state(&root, &state)?;
    Ok(limit)
}
pub use crate::plugin_host::tools::{HttpAccess, PluginTools};

pub async fn status() -> anyhow::Result<NativePluginStatus> {
    let plugin_root = root()?;
    // Classify missing packages in the same registry snapshot as loaded ones.
    let (installed, missing_disabled_plugins) = tokio::task::spawn_blocking({
        let root = plugin_root.clone();
        move || -> anyhow::Result<_> {
            let mut missing = BTreeMap::new();
            let installed =
                plugin_host::store::load_installed_plugins_with_missing(&root, |id, record| {
                    let action = if record.plan.is_some() {
                        MissingPluginAction::Update
                    } else {
                        MissingPluginAction::ReviewSource
                    };
                    missing.insert(id, action);
                })?;
            Ok((installed, missing))
        }
    })
    .await??;
    let health = load_health_records(&plugin_root)?;
    let plugin_reports = plugin_host::reports::status(&plugin_root, &installed);
    let toasts = plugin_host::toasts::pending(&plugin_root, &installed);
    let node_ver = plugin_node().await.map(|(_, version)| version);
    let plugins = installed.into_iter().map(summary_of).collect();
    Ok(NativePluginStatus {
        toasts,
        plugin_platform: crate::plugin::negotiation::diagnostics(),
        dropped_observer_events: plugin_host::store::observer_drops(&plugin_root)?,
        market_url: market_url()?,
        node_available: node_ver.is_some(),
        node_version: node_ver,
        plugins,
        missing_disabled_plugins,
        health,
        plugin_reports,
    })
}

pub async fn search_market(query: &str, limit: usize) -> anyhow::Result<Vec<MarketEntry>> {
    ensure!(query.len() <= 256, "market search query is too long");
    ensure!((1..=100).contains(&limit), "market limit must be 1..=100");
    let plugin_root = root()?;
    let state = load_state(&plugin_root)?;
    let installed = load_installed_plugins(&plugin_root)?;
    let versions: BTreeMap<String, String> = installed
        .into_iter()
        .map(|p| (p.manifest.id, p.manifest.version))
        .collect();
    let index = fetch_market_index(&market_url()?).await?;
    let terms: Vec<String> = query
        .trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let mut out = Vec::new();
    for mut entry in index.plugins {
        if !matches_terms(&entry, &terms) {
            continue;
        }
        if let Some(rec) = state.plugins.get(&entry.id) {
            entry.installed = true;
            entry.enabled = rec.enabled;
            entry.installed_version = versions.get(&entry.id).cloned();
        }
        out.push(entry);
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

pub async fn install(source: &str) -> anyhow::Result<InstalledPluginSummary> {
    install_with_grants(source, &[], &[], &[], &[], false).await
}

pub async fn install_with_grants(
    source: &str,
    grants: &[String],
    origins: &[String],
    auth_origins: &[String],
    credentials: &[String],
    allow_legacy: bool,
) -> anyhow::Result<InstalledPluginSummary> {
    install_with_approval(
        source,
        &PluginApproval {
            grant: grants.to_vec(),
            grant_origin: origins.to_vec(),
            grant_auth_origin: auth_origins.to_vec(),
            grant_credential: credentials.to_vec(),
            ..PluginApproval::default()
        },
        allow_legacy,
    )
    .await
}

pub async fn install_with_approval(
    source: &str,
    approval: &PluginApproval,
    allow_legacy: bool,
) -> anyhow::Result<InstalledPluginSummary> {
    ensure!(
        !allow_legacy || approval.grant.is_empty(),
        "legacy downgrade cannot include v2 grants"
    );
    install_impl(source, approval, allow_legacy, None).await
}

pub async fn update(id: &str) -> anyhow::Result<InstalledPluginSummary> {
    update_with_approval(id, &PluginApproval::default()).await
}

pub async fn update_with_approval(
    id: &str,
    approval: &PluginApproval,
) -> anyhow::Result<InstalledPluginSummary> {
    update_with_source(id, None, approval).await
}

pub async fn update_with_source(
    id: &str,
    source: Option<&str>,
    approval: &PluginApproval,
) -> anyhow::Result<InstalledPluginSummary> {
    let plugin_root = root()?;
    let dir = installed_dir(&plugin_root, id)?;
    if source.is_none()
        && approval == &PluginApproval::default()
        && tokio::fs::symlink_metadata(&dir)
            .await
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return restore_missing_plugin(plugin_root, dir, id).await;
    }
    let p = load_plugin(&plugin_root, id)?;
    let external =
        crate::plugin_host::source::ExternalSource::parse(plan::recorded_source(&p.record))?;
    ensure!(
        source.is_some() || external.is_none(),
        "this plugin is pinned; select an exact --source using plugin update-check and plugin plan --update"
    );
    let source = plan::update_source(&p, source)?;
    install_impl(&source, approval, false, Some(&p)).await
}

// Restore the exact approved files. A normal install would renegotiate grants,
// run plugin code and replace the user's installation record.
async fn restore_missing_plugin(
    plugin_root: PathBuf,
    dir: PathBuf,
    id: &str,
) -> anyhow::Result<InstalledPluginSummary> {
    let (plugin_root, record, staging) = tokio::task::spawn_blocking({
        let id = id.to_owned();
        move || -> anyhow::Result<_> {
            let record = load_state(&plugin_root)?
                .plugins
                .remove(&id)
                .with_context(|| format!("native plugin `{id}` is not installed"))?;
            let staging = tempfile::tempdir_in(&plugin_root).context("stage missing plugin")?;
            Ok((plugin_root, record, staging))
        }
    })
    .await??;
    let receipt = record.plan.as_ref().context(
        "missing plugin has no approval receipt. Review the source with plugin plan and reinstall",
    )?;
    ensure!(
        receipt.source == record.source,
        PlanDenial::Stale("the recorded plugin source has changed")
    );
    let candidate = plan::Candidate::stage(
        plan::recorded_source(&record),
        staging.path(),
        record.activation.is_some(),
        Some(&receipt.source_identity),
    )
    .await?;
    ensure!(
        candidate.manifest.id == id && candidate.source == record.source,
        PlanDenial::Stale("the original plugin identity has changed")
    );
    tokio::task::spawn_blocking(move || {
        let manifest = candidate.manifest;
        let id = &manifest.id;
        plugin_host::store::validate_plan_receipt(staging.path(), &manifest, &record).context(
            PlanDenial::Stale(
                "cannot verify the original plugin bundle. Review the source with plugin plan",
            ),
        )?;
        let data_dir = plugin_host::store::installation_data_dir(&plugin_root, &manifest, &record)?;
        // A concurrent install or removal wins. Never replace an existing directory.
        let lock = lock_state(&plugin_root)?;
        ensure!(
            load_state(&plugin_root)?.plugins.get(id) == Some(&record)
                && dir
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            PlanDenial::Stale("installation changed during recovery")
        );
        let parent = dir
            .parent()
            .context("installed plugin path has no parent")?;
        match parent.symlink_metadata() {
            Ok(metadata) => ensure!(metadata.is_dir(), "invalid installed plugins directory"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ensure_owner_only_dir(parent)?,
            Err(e) => return Err(e).context("inspect installed plugins directory"),
        }
        fs::rename(staging.path(), &dir).context("restore missing plugin directory")?;
        let _ = staging.keep();
        notify_plugin_reload(&plugin_root)?;
        drop(lock);
        let _ = plugin_host::store::record_lifecycle(&plugin_root, id, "restored");
        Ok(summary_of(LoadedPlugin {
            manifest,
            record,
            dir,
            data_dir,
        }))
    })
    .await?
}

async fn install_impl(
    source: &str,
    approval: &PluginApproval,
    allow_legacy: bool,
    expected: Option<&LoadedPlugin>,
) -> anyhow::Result<InstalledPluginSummary> {
    let plugin_root = root()?;
    ensure_owner_only_dir(&plugin_root)?;
    let staging = tempfile::tempdir_in(&plugin_root).context("create plugin staging directory")?;
    let candidate = plan::Candidate::stage(
        source,
        staging.path(),
        !allow_legacy
            && (approval.approve_plan.is_some()
                || !approval.grant.is_empty()
                || expected.is_some_and(|p| p.manifest.schema_version == 2)),
        None,
    )
    .await?;
    let manifest = &candidate.manifest;
    ensure!(
        expected.is_none_or(|p| p.manifest.id == manifest.id),
        "updated source changed plugin identity"
    );
    let state = load_state(&plugin_root)?;
    let previous = state.plugins.get(&manifest.id).cloned();
    ensure!(
        expected.is_none_or(|p| previous.as_ref() == Some(&p.record)),
        PlanDenial::Stale("installation changed during update")
    );
    ensure!(
        allow_legacy
            || manifest.schema_version == 2
            || previous.as_ref().is_none_or(|r| r.activation.is_none()),
        "refusing implicit downgrade: use --allow-legacy-downgrade"
    );
    let mixin_agent_id = manifest
        .capabilities
        .agent
        .as_ref()
        .map(|cap| cap.id.clone());
    validate_agent_install_conflicts(
        &plugin_root,
        &state,
        &manifest.id,
        previous.as_ref(),
        mixin_agent_id.as_deref(),
    )?;
    validate_provider_install_conflicts(
        &plugin_root,
        &state,
        &manifest.id,
        manifest.capabilities.provider.as_ref(),
    )?;
    drop(state);

    let needs_approval = approval.approve_plan.is_some()
        || !approval.grant_scope.is_empty()
        || candidate.is_external()
        || !manifest.extensions.is_empty()
        || expected.is_some_and(|p| plan::legacy_update_requires_plan(p, manifest))
        || previous
            .as_ref()
            .is_some_and(|r| r.plan.is_some() && expected.is_some());
    // Remember the actual index even when a legacy artifact is selected.
    // Otherwise changing a custom market could silently transfer private data.
    let mut receipt = if needs_approval
        || manifest.schema_version == 2
        || candidate.source.starts_with("market:")
    {
        let receipt = candidate.inspect(staging.path(), previous.as_ref()).await?;
        if needs_approval {
            candidate.authorize_plan(&receipt, approval, previous.as_ref(), expected.is_some())?;
        }
        Some(receipt)
    } else {
        None
    };
    let same_source = previous
        .as_ref()
        .is_none_or(|old| candidate.matches_source(old));
    check_source_credentials(&plugin_root, &manifest.id, same_source)?;
    // A plain install can otherwise replace a namesake and silently reset its settings.
    // Any supplied digest has already been checked against the candidate and prior record.
    ensure!(
        same_source || approval.approve_plan.is_some(),
        PlanDenial::Permission(format!(
            "kept plugin `{id}` unchanged because the source differs or cannot be verified. \
             Replacement resets settings and grants. Compare `plugin source {id} --json` with \
             `plugin plan SOURCE --json`. Use --approve-plan to confirm replacement",
            id = manifest.id
        ))
    );
    let settings = previous
        .as_ref()
        .filter(|_| same_source)
        .map(|r| r.settings.clone())
        .unwrap_or_default();
    plugin_host::extensions::validate_settings(manifest, &settings)?;

    let mut migration = None;
    if let Some(target_version) = Ledger::version_of(manifest)
        && candidate.reusable_receipt(previous.as_ref()).is_some()
    {
        let old = load_plugin(&plugin_root, &manifest.id)?;
        let state = Ledger::load(&plugin_root, &old)?;
        if state.version != 0 && state.version != target_version {
            migration = Some(
                json!({"revision":state.revision,"value":state.state,"version":state.version,"target_version":target_version}),
            );
        }
    }
    let (activation, migrated) =
        match plan::activation_for(&candidate, approval, expected.and(previous.as_ref()))? {
            Some(offer) => {
                let (activation, migrated) = plugin_host::sidecar::preflight_with_state(
                    &plugin_root,
                    staging.path(),
                    manifest,
                    offer,
                    migration,
                )
                .await?;
                (Some(activation), migrated)
            }
            None => (None, None),
        };
    if let Some(receipt) = &mut receipt {
        receipt.activation_digest = plugin_host::sha256_hex(&serde_json::to_vec(&activation)?);
        let stage = staging.path().to_path_buf();
        let digest = tokio::task::spawn_blocking(move || plugin_host::store::bundle_digest(&stage))
            .await??;
        ensure!(
            receipt.bundle_digest == digest,
            PlanDenial::Stale("staged bundle has changed")
        );
    }
    prewarm_node_runtime(&plugin_root, manifest).await;
    let directory = installed_dir(&plugin_root, &manifest.id)?;
    SHARED_SIDECAR_POOL.evict_installation(&directory).await;
    commit_staged_plugin_install(
        &plugin_root,
        staging,
        manifest,
        InstalledPluginRecord {
            activation,
            plan: receipt,
            tools_http_access: HttpAccess::Off,
            tools_http_daily_calls: None,
            enabled: previous.as_ref().is_none_or(|p| p.enabled),
            source: candidate.source.clone(),
            installed_at_ms: now_ms(),
            mixin_provider_id: manifest
                .capabilities
                .provider
                .as_ref()
                .map(|cap| mixin_provider_id_for(&cap.provider_id)),
            mixin_agent_id,
            settings,
        },
        previous.as_ref(),
        migrated,
        same_source,
    )?;
    SHARED_SIDECAR_POOL.evict_installation(&directory).await;

    if manifest.capabilities.provider.is_some()
        && let Err(error) = sync_provider_plugin(&manifest.id).await
    {
        tracing::warn!(
            plugin_id = %manifest.id,
            error = %format!("{error:#}"),
            "installed provider plugin but initial model sync failed"
        );
    }

    let _ = plugin_host::store::record_lifecycle(&plugin_root, &manifest.id, "installed");
    let loaded = load_plugin(&plugin_root, &manifest.id)?;
    Ok(summary_of(loaded))
}

fn check_source_credentials(plugin_root: &Path, id: &str, same_source: bool) -> anyhow::Result<()> {
    ensure!(
        same_source || load_plugin_secrets(plugin_root, id)?.is_empty(),
        PlanDenial::Permission(
            "remove the previous installation before changing a credential-bearing source".into()
        )
    );
    Ok(())
}

fn commit_staged_plugin_install(
    plugin_root: &Path,
    staging: tempfile::TempDir,
    manifest: &PluginManifest,
    mut record: InstalledPluginRecord,
    previous: Option<&InstalledPluginRecord>,
    migrated: Option<Value>,
    same_source: bool,
) -> anyhow::Result<()> {
    let _lock = lock_state(plugin_root)?;
    let mut state = load_state(plugin_root)?;
    ensure!(
        state.plugins.get(&manifest.id) == previous,
        PlanDenial::Stale("installation or authorization changed")
    );
    // A v1 config write may have saved credentials without changing this record.
    // Recheck while holding the writer's lock, before replacing any files.
    check_source_credentials(plugin_root, &manifest.id, same_source)?;
    validate_agent_install_conflicts(
        plugin_root,
        &state,
        &manifest.id,
        previous,
        record.mixin_agent_id.as_deref(),
    )?;
    validate_provider_install_conflicts(
        plugin_root,
        &state,
        &manifest.id,
        manifest.capabilities.provider.as_ref(),
    )?;

    let target_dir = installed_dir(plugin_root, &manifest.id)?;
    let had_previous_provider = previous
        .and_then(|prev| prev.mixin_provider_id.as_deref())
        .is_some();
    let destination = plugin_host::store::installation_data_dir(plugin_root, manifest, &record)?;
    // Only migrate a currently installed legacy ledger from the same verified
    // source. An unrelated install reusing an ID must not inherit its data.
    let migrate_legacy = same_source
        && manifest.id == "model-fingerprint"
        && !manifest.extensions.is_empty()
        && previous.is_some_and(|old| old.activation.is_none());
    let pending = if let Some(update) = migrated {
        let old = load_plugin(plugin_root, &manifest.id)?;
        let mut ledger = Ledger::load(plugin_root, &old)?;
        record
            .plan
            .as_mut()
            .context("missing migration receipt")?
            .state_generation = uuid::Uuid::new_v4().to_string();
        let next = LoadedPlugin {
            manifest: manifest.clone(),
            record: record.clone(),
            dir: target_dir.clone(),
            data_dir: destination.clone(),
        };
        ledger.change_state(&next, &update)?;
        Some((ledger, next))
    } else {
        None
    };
    state.plugins.insert(manifest.id.clone(), record);

    install_dir_with_backup(staging, &target_dir, || {
        ensure_owner_only_dir(&destination)?;
        if migrate_legacy {
            let old = data_dir(plugin_root, &manifest.id)?.join("fingerprint-db.json");
            let target = destination.join("fingerprint-db.json");
            if old.try_exists()? && !target.try_exists()? {
                ensure!(old.symlink_metadata()?.is_file(), "invalid legacy ledger");
                let bytes = fs::read(old)?;
                ensure!(
                    serde_json::from_slice::<Value>(&bytes)?.is_object(),
                    "invalid legacy ledger"
                );
                crate::platform::write_owner_only(&target, &bytes)?;
            }
        }
        if manifest.capabilities.provider.is_none()
            && (had_previous_provider
                || crate::config::load_stored_config_read_only()?.is_some_and(|c| {
                    c.providers
                        .iter()
                        .any(|p| p.native_plugin_id.as_deref() == Some(&manifest.id))
                }))
        {
            remove_plugin_provider_from_config(&manifest.id)?;
        }
        if let Some((ledger, next)) = &pending {
            ledger.save(plugin_root, next)?;
        }
        let commit = plugin_host::store::commit_registry(plugin_root, &state);
        if commit.is_err()
            && let Some((_, next)) = &pending
        {
            // This generation has a fresh UUID and has never been published.
            let path = plugin_host::extensions::path(plugin_root, next)?;
            if let Err(error) = fs::remove_file(path) {
                tracing::warn!(%error,"failed to remove unpublished state generation");
            }
        }
        commit
    })?;
    notify_plugin_reload(plugin_root)
}

fn notify_plugin_reload(plugin_root: &Path) -> anyhow::Result<()> {
    plugin_host::touch_pipeline_generation(plugin_root).map_err(|source| {
        super::error::OperationError::AfterCommit {
            stage: "plugin_reload",
            source,
        }
    })?;
    Ok(())
}

fn install_dir_with_backup<T>(
    staging: tempfile::TempDir,
    target_dir: &Path,
    after_swap: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let target_parent = target_dir
        .parent()
        .context("installed plugin path has no parent")?;
    ensure_owner_only_dir(target_parent)?;
    let backup_holder =
        tempfile::tempdir_in(target_parent).context("create plugin backup directory")?;
    let backup_path = backup_holder.path().join("previous");
    let had_existing = target_dir.exists();
    if had_existing {
        fs::rename(target_dir, &backup_path).with_context(|| {
            format!("back up existing plugin directory {}", target_dir.display())
        })?;
    }
    let staged_path = staging.path().to_path_buf();
    if let Err(error) = fs::rename(&staged_path, target_dir) {
        if had_existing {
            let _ = fs::rename(&backup_path, target_dir);
        }
        return Err(error)
            .with_context(|| format!("move staged plugin into {}", target_dir.display()));
    }
    let _ = staging.keep();
    match after_swap() {
        Ok(result) => Ok(result),
        Err(error) => {
            let _ = fs::remove_dir_all(target_dir);
            if had_existing {
                let _ = fs::rename(&backup_path, target_dir);
            }
            Err(error)
        }
    }
}

async fn prewarm_node_runtime(plugin_root: &Path, manifest: &PluginManifest) {
    // Provider plugins provision Node through their initial model sync.
    if manifest.capabilities.provider.is_none()
        && manifest.runtime.kind == PluginRuntimeKind::NodeStdio
        && let Err(error) = ensure_plugin_node(plugin_root).await
    {
        tracing::warn!(
            plugin_id = %manifest.id,
            error = %format!("{error:#}"),
            "on-demand Node.js runtime download failed; the plugin will retry on first use"
        );
    }
}

pub async fn remove(id: &str) -> anyhow::Result<()> {
    validate_plugin_id(id)?;
    let plugin_root = root()?;
    let directory = installed_dir(&plugin_root, id)?;
    SHARED_SIDECAR_POOL.evict_installation(&directory).await;

    {
        let _lock = lock_state(&plugin_root)?;
        let mut state = load_state(&plugin_root)?;
        let removed = state
            .plugins
            .get(id)
            .cloned()
            .with_context(|| format!("native plugin `{id}` is not installed"))?;

        if let Some(agent_id) = resolve_record_agent_id(&plugin_root, id, &removed) {
            ensure_agent_disconnected(&agent_id, "removing", id)?;
        }

        // Commit main provider removal first so a failed config write never leaves
        // a dangling provider pointing at a deleted plugin directory.
        if plugin_owns_provider(&plugin_root, id, &removed)? {
            remove_plugin_provider_from_config(id)?;
        }

        state.plugins.remove(id);
        save_state(&plugin_root, &state)?;
        remove_plugin_secrets(&plugin_root, id)?;
        plugin_host::store::clear_checkin_state(&plugin_root, id)?;
        clear_plugin_health(&plugin_root, id)?;
        plugin_host::reports::clear(&plugin_root, id)?;
        plugin_host::toasts::clear(&plugin_root, id)?;
        let dir = installed_dir(&plugin_root, id)?;
        if dir.exists() {
            fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
        }
    }
    SHARED_SIDECAR_POOL.evict_installation(&directory).await;
    Ok(())
}

pub async fn set_enabled(id: &str, enabled: bool) -> anyhow::Result<InstalledPluginSummary> {
    validate_plugin_id(id)?;
    let plugin_root = root()?;
    {
        let _lock = lock_state(&plugin_root)?;
        let mut state = load_state(&plugin_root)?;
        let record = state
            .plugins
            .get(id)
            .cloned()
            .with_context(|| format!("native plugin `{id}` is not installed"))?;
        if enabled && record.plan.is_some() {
            load_plugin(&plugin_root, id)?;
        }
        if !enabled && let Some(agent_id) = resolve_record_agent_id(&plugin_root, id, &record) {
            ensure_agent_disconnected(&agent_id, "disabling", id)?;
        }
        if !enabled {
            clear_plugin_health(&plugin_root, id)?;
            plugin_host::reports::clear(&plugin_root, id)?;
            plugin_host::toasts::clear(&plugin_root, id)?;
        }
        if plugin_owns_provider(&plugin_root, id, &record)? {
            crate::config::mutate_stored_config(|config| {
                if let Some(provider) = config
                    .providers
                    .iter_mut()
                    .find(|p| p.native_plugin_id.as_deref() == Some(id))
                {
                    provider.enabled = enabled;
                }
                Ok(())
            })
            .with_context(|| format!("update enabled state for managed plugin `{id}`"))?;
        }
        if let Some(record) = state.plugins.get_mut(id) {
            if record.enabled != enabled
                && let Some(a) = record.activation.as_mut()
            {
                a.grant_revision = uuid::Uuid::new_v4().to_string();
                if let Some(plan) = &mut record.plan {
                    plan.activation_digest =
                        plugin_host::sha256_hex(&serde_json::to_vec(&record.activation)?);
                }
            }
            record.enabled = enabled;
        }
        save_state(&plugin_root, &state)?;
    }
    let _ = plugin_host::store::record_lifecycle(
        &plugin_root,
        id,
        if enabled { "enabled" } else { "disabled" },
    );
    if !enabled {
        SHARED_SIDECAR_POOL
            .evict_installation(&installed_dir(&plugin_root, id)?)
            .await;
    }
    let loaded = load_plugin(&plugin_root, id)?;
    Ok(summary_of(loaded))
}

pub fn get_config(id: &str) -> anyhow::Result<PluginConfigView> {
    let plugin_root = root()?;
    let loaded = load_plugin(&plugin_root, id)?;
    let values = effective_settings(&loaded.manifest, &loaded.record.settings);
    let secrets = load_plugin_secrets(&plugin_root, id)?;
    Ok(PluginConfigView {
        plugin_id: id.to_owned(),
        values,
        configured_secrets: secrets.keys().cloned().collect(),
    })
}

pub async fn set_config(
    id: &str,
    values: BTreeMap<String, Value>,
    secret_updates: BTreeMap<String, Option<String>>,
) -> anyhow::Result<PluginConfigView> {
    validate_plugin_id(id)?;
    let plugin_root = root()?;
    let has_provider = {
        let _lock = lock_state(&plugin_root)?;
        let loaded = load_plugin(&plugin_root, id)?;
        validate_settings_patch(&loaded.manifest, &values, &secret_updates)
            .map_err(|source| super::error::OperationError::BeforeCommit { source })?;

        let mut state = load_state(&plugin_root)?;
        let record = state
            .plugins
            .get_mut(id)
            .with_context(|| format!("native plugin `{id}` is not installed"))?;
        if let Some(a) = record.activation.as_mut() {
            a.grant_revision = uuid::Uuid::new_v4().to_string();
            if let Some(plan) = &mut record.plan {
                plan.activation_digest =
                    plugin_host::sha256_hex(&serde_json::to_vec(&record.activation)?);
            }
        }
        for (key, value) in values {
            if value.is_null() {
                record.settings.remove(&key);
            } else {
                record.settings.insert(key, value);
            }
        }
        plugin_host::extensions::validate_settings(&loaded.manifest, &record.settings)?;
        save_state(&plugin_root, &state)?;

        if !secret_updates.is_empty() {
            update_plugin_secrets(&plugin_root, id, |secrets| {
                for (key, maybe_val) in secret_updates {
                    match maybe_val {
                        Some(val) if !val.is_empty() => {
                            secrets.insert(key, val);
                        }
                        _ => {
                            secrets.remove(&key);
                        }
                    }
                }
                true
            })?;
        }
        loaded.manifest.capabilities.provider.is_some()
    };

    SHARED_SIDECAR_POOL
        .evict_installation(&installed_dir(&plugin_root, id)?)
        .await;
    if has_provider {
        let _ = sync_provider_plugin(id).await;
    }
    get_config(id)
}

pub async fn sync_provider_plugin(id: &str) -> anyhow::Result<usize> {
    let plugin_root = root()?;
    let loaded = load_plugin(&plugin_root, id)?;
    let initial_cap = loaded
        .manifest
        .capabilities
        .provider
        .as_ref()
        .with_context(|| format!("plugin `{id}` is not a provider plugin"))?;
    let expected_provider_id = initial_cap.provider_id.clone();
    let models = fetch_plugin_models(&plugin_root, &loaded).await?;
    let model_count = models.len();
    let no_sampling: std::collections::BTreeSet<_> = models
        .iter()
        .filter(|m| m.temperature == Some(false))
        .map(|m| m.id.clone())
        .collect();
    let wire = loaded.manifest.schema_version == 2 && loaded.allows("provider.wire_policy@1");
    let provider_models: Vec<ProviderModel> = models.into_iter().map(into_provider_model).collect();

    let _lock = lock_state(&plugin_root)?;
    let current = load_plugin(&plugin_root, id)
        .with_context(|| format!("native plugin `{id}` is no longer installed"))?;
    anyhow::ensure!(
        current.record.installed_at_ms == loaded.record.installed_at_ms
            && current.record.activation == loaded.record.activation
            && (current.manifest.schema_version == 1 || current.record.enabled),
        "native plugin `{id}` changed during model sync"
    );
    let cap = current
        .manifest
        .capabilities
        .provider
        .as_ref()
        .with_context(|| format!("plugin `{id}` is no longer a provider plugin"))?;
    anyhow::ensure!(
        cap.provider_id == expected_provider_id,
        "plugin `{id}` provider capability changed during model sync"
    );
    let mixin_provider_id = mixin_provider_id_for(&cap.provider_id);
    crate::config::mutate_stored_config(|config| {
        if let Some(conflict) = config
            .providers
            .iter()
            .find(|p| p.id == mixin_provider_id && p.native_plugin_id.as_deref() != Some(id))
        {
            anyhow::bail!(
                "provider id `{}` is already owned by another provider configuration (`{}`)",
                mixin_provider_id,
                conflict
                    .native_plugin_id
                    .as_deref()
                    .unwrap_or("builtin_or_custom")
            );
        }
        if let Some(existing) = config
            .providers
            .iter_mut()
            .find(|p| p.native_plugin_id.as_deref() == Some(id))
        {
            existing.id = mixin_provider_id;
            existing.display_name = cap.display_name.clone();
            existing.protocol = cap.protocol;
            existing.base_url = cap.base_url.clone();
            existing.api_path = cap.api_path.clone();
            existing.website_url = cap.website_url.clone();
            existing.request_policy.plugin_model_endpoints = wire;
            existing.request_policy.plugin_no_sampling = no_sampling;
            existing.request_policy.session_affinity_header = cap.session_affinity_header.clone();
            existing.request_policy.request_id_headers = cap.request_id_headers.clone();
            existing.native_plugin_id = Some(id.to_owned());
            // Sync also runs after login and permission updates. Only an explicit
            // enable operation may reopen a provider the user turned off.
            existing.enabled &= current.record.enabled;
            let _ = apply_discovered_models(existing, provider_models.clone());
            existing.models_refreshed_at_ms = Some(now_ms());
            existing.models_refresh_error = None;
        } else {
            let mut provider = ProviderPreset::Custom.create(&mixin_provider_id, "");
            provider.display_name = cap.display_name.clone();
            provider.protocol = cap.protocol;
            provider.base_url = cap.base_url.clone();
            provider.api_path = cap.api_path.clone();
            provider.website_url = cap.website_url.clone();
            provider.request_policy.plugin_model_endpoints = wire;
            provider.request_policy.plugin_no_sampling = no_sampling;
            provider.request_policy.session_affinity_header = cap.session_affinity_header.clone();
            provider.request_policy.request_id_headers = cap.request_id_headers.clone();
            provider.model_source = ProviderModelSource::Static;
            provider.native_plugin_id = Some(id.to_owned());
            provider.enabled = current.record.enabled;
            provider.selected_models = provider_models.iter().map(|m| m.id.clone()).collect();
            provider.cached_models = provider_models;
            provider.models_refreshed_at_ms = Some(now_ms());
            config.providers.push(provider);
        }
        Ok(())
    })?;
    Ok(model_count)
}

pub async fn fetch_provider_quota_rows(
    plugin_id: &str,
    provider: &ProviderDefinition,
) -> anyhow::Result<Vec<Value>> {
    let plugin_root = root()?;
    let loaded = load_plugin(&plugin_root, plugin_id)?;
    if !loaded.record.enabled {
        return Ok(Vec::new());
    }
    if loaded.manifest.schema_version == 2
        && loaded.activation().is_ok_and(|a| a.api.minor >= 1)
        && !loaded
            .manifest
            .capabilities
            .provider
            .as_ref()
            .is_some_and(|provider| provider.supports_quota)
    {
        return Ok(Vec::new());
    }
    let raw = SHARED_SIDECAR_POOL
        .call_plugin(
            &plugin_root,
            &loaded,
            "provider.fetch_quota",
            json!({ "provider_id": provider.id }),
        )
        .await?;
    ensure!(
        loaded.manifest.schema_version == 1 || raw.get("windows").is_some(),
        "v2 quota response requires windows"
    );
    let include_details = loaded.activation().is_ok_and(|a| a.api.minor >= 1);
    let mut raw_rows = raw.get("windows").cloned().unwrap_or(raw);
    if !include_details && let Some(rows) = raw_rows.as_array_mut() {
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            for key in [
                "kind",
                "balance",
                "credits",
                "free",
                "marker",
                "outlasts",
                "runs_out_at",
                "runs_out",
                "sessions",
            ] {
                row.remove(key);
            }
        }
    }
    let mut rows: Vec<QuotaWindowRow> =
        serde_json::from_value(raw_rows).map_err(|_| anyhow!("invalid provider quota response"))?;
    if loaded.manifest.schema_version == 2 {
        for row in &mut rows {
            if row.error.is_some() {
                row.error = Some("Provider quota unavailable.".into());
            }
        }
    }
    Ok(rows
        .into_iter()
        .map(|row| quota_row_to_json(provider, row, include_details))
        .collect())
}

pub fn query(id: &str, metric: Option<&str>) -> anyhow::Result<Value> {
    query_with_age(id, metric, None)
}

pub fn query_with_age(
    id: &str,
    metric: Option<&str>,
    max_age_secs: Option<u64>,
) -> anyhow::Result<Value> {
    let root = root()?;
    let plugin = load_plugin(&root, id)?;
    ensure!(
        plugin.record.enabled
            && plugin.manifest.schema_version == 2
            && plugin.allows("metrics.own@1"),
        PlanDenial::ReadDenied("metrics.own@1 is not active")
    );
    let _guard = plugin.effect_guard(&root)?;
    let ledger = Ledger::load(&root, &plugin).context(PlanDenial::Unavailable)?;
    let mut result = ledger.query(&plugin);
    if ledger.updated_ms != 0
        && max_age_secs.is_some_and(|secs| {
            now_ms().saturating_sub(ledger.updated_ms) > secs.saturating_mul(1000)
        })
    {
        result["read_status"] = json!("stale");
    }
    if let Some(key) = metric {
        let value = result["values"]
            .get(key)
            .context("undeclared metric")?
            .clone();
        result["values"] = json!({(key):value});
    }
    Ok(result)
}

pub fn explain(id: &str, provider: &str, model: &str) -> anyhow::Result<Value> {
    let root = root()?;
    let plugin = load_plugin(&root, id)?;
    let compiled = plugin_host::CompiledDeclarative::compile(std::slice::from_ref(&plugin));
    let policy = compiled.changes(provider, model);
    let mut eligible = Vec::new();
    let mut excluded = Vec::new();
    let mut subscriptions = BTreeMap::new();
    for item in &plugin.manifest.extensions {
        let matched = match &item.kind {
            Registration::Subscription {
                event,
                providers,
                models,
                ..
            } => {
                subscriptions.insert(&item.id, event);
                (providers.is_empty() || providers.iter().any(|p| p == provider))
                    && (models.is_empty() || models.iter().any(|m| m == model))
            }
            Registration::Transform { .. } => compiled.redacts(provider),
            _ => continue,
        };
        if matched && plugin.record.enabled {
            eligible.push(&item.id)
        } else {
            excluded.push(&item.id)
        }
    }
    let coverage = if policy {
        "enforced"
    } else if !eligible.is_empty() {
        "observe_only"
    } else {
        "out_of_scope"
    };
    let stats = if plugin.manifest.schema_version == 2
        && plugin.allows("metrics.own@1")
        && plugin.record.enabled
    {
        Some(query(id, None)?)
    } else {
        None
    };
    Ok(
        json!({"id":id,"enabled":plugin.record.enabled,"provider":provider,"model":model,
        "eligible":eligible,"excluded":excluded,"events":subscriptions,"coverage":coverage,"opaque_messages":if policy {"reject"}else{"unsupported"},
        "metrics":stats,"host_dropped_events":plugin_host::store::observer_drops(&root)?}),
    )
}

fn verified_target(
    plugin: &LoadedPlugin,
    provider: &str,
    model: Option<&str>,
) -> anyhow::Result<Value> {
    plugin.activation()?.permits("ui.target@1")?;
    check_target(provider, model)
}

fn check_target(provider: &str, model: Option<&str>) -> anyhow::Result<Value> {
    let config = crate::config::load_stored_config_read_only()?.unwrap_or_default();
    let target = config
        .providers
        .iter()
        .find(|p| p.enabled && p.id == provider)
        .context("unknown or disabled target provider")?;
    let mut result = json!({"provider_id":provider});
    if let Some(model) = model {
        ensure!(
            target.selected_models.iter().any(|m| m == model)
                || (target.selected_models.is_empty()
                    && target.cached_models.iter().any(|m| m.id == model)),
            "unknown target model"
        );
        result["model_id"] = json!(model);
    }
    Ok(result)
}

pub async fn render_view(id: &str, slot: Option<&str>) -> anyhow::Result<UiView> {
    render_view_for(id, slot, None, None, None).await
}
pub async fn render_view_for(
    id: &str,
    slot: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
    locale: Option<&str>,
) -> anyhow::Result<UiView> {
    let plugin_root = root()?;
    let loaded = load_plugin(&plugin_root, id)?;
    if loaded.manifest.schema_version == 2 {
        loaded.check_current(&plugin_root)?;
        let slot = slot.unwrap_or("plugin_detail");
        let checkin =
            if matches!(slot, "plugin_detail" | "quota_wall") && loaded.allows("auth.checkin@1") {
                Some(plugin_host::account_checkins::status(
                    &plugin_root,
                    &loaded,
                )?)
            } else {
                None
            };
        let checkin_block = checkin.as_ref().map(account_checkin_view);
        let host_only = !loaded.allows("ui.view@1")
            || !loaded.manifest.ui.slots.iter().any(|declared| {
                matches!(
                    (slot, declared),
                    ("plugin_detail", crate::plugin::UiSlot::PluginDetail)
                        | ("quota_wall", crate::plugin::UiSlot::QuotaWall)
                )
            });
        if let Some(block) = checkin_block.as_ref().filter(|_| host_only) {
            return Ok(serde_json::from_value(json!({"plugin_id":id,
                "title":loaded.manifest.name,"blocks":[block]}))?);
        }
        loaded.activation()?.permits("ui.view@1")?;
        let slot_id = match slot {
            "plugin_detail" => crate::plugin::UiSlot::PluginDetail,
            "quota_wall" => crate::plugin::UiSlot::QuotaWall,
            "dashboard_card" => crate::plugin::UiSlot::DashboardCard,
            "provider_badge" => crate::plugin::UiSlot::ProviderBadge,
            "model_row" => crate::plugin::UiSlot::ModelRow,
            _ => anyhow::bail!("inactive UI slot"),
        };
        ensure!(
            loaded.manifest.ui.slots.contains(&slot_id),
            "inactive UI slot: undeclared UI slot"
        );
        let mut input = json!({"slot":slot,"supported_blocks":["notice","summary_cards","progress_list","table","key_values","badges","text"]});
        if matches!(slot, "provider_badge" | "model_row") {
            ensure!(
                (slot == "model_row") == model.is_some(),
                "invalid slot target"
            );
            input["target"] =
                verified_target(&loaded, provider.context("provider is required")?, model)?;
        }
        if let Some(lang) = locale {
            ensure!(
                lang.len() <= 32 && lang.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "invalid locale"
            );
            input["locale"] = json!(lang);
        }
        if !loaded.manifest.extensions.is_empty() {
            let _guard = loaded.effect_guard(&plugin_root)?;
            if let Some(view) =
                Ledger::load(&plugin_root, &loaded)?.view(&loaded, slot_id, locale.unwrap_or("en"))
            {
                return Ok(view);
            }
            ensure!(
                loaded.manifest.runtime.kind == PluginRuntimeKind::NodeStdio,
                "unregistered view"
            );
        }
        if loaded.manifest.runtime.kind == PluginRuntimeKind::Declarative {
            return Ok(render_declarative_view(&loaded, &Default::default(), &[]));
        }
        let raw = SHARED_SIDECAR_POOL
            .call_plugin(&plugin_root, &loaded, "ui.render", input)
            .await?;
        let mut wire = raw;
        wire.as_object_mut()
            .context("invalid view")?
            .insert("plugin_id".into(), json!(id));
        let mut view: UiView = serde_json::from_value(wire).context("invalid v2 view")?;
        view.blocks.extend(checkin_block);
        return Ok(view);
    }
    ensure!(
        !matches!(slot, Some("model_row" | "provider_badge")),
        "target views require schema 2"
    );
    let telemetry = load_telemetry(&plugin_root)?;
    let health = load_health_records(&plugin_root)?;
    match loaded.manifest.runtime.kind {
        PluginRuntimeKind::Declarative => Ok(render_declarative_view(&loaded, &telemetry, &health)),
        PluginRuntimeKind::NodeStdio => {
            let budget_used = probe_budget_usage(&plugin_root, id);
            let raw = SHARED_SIDECAR_POOL
                .call_plugin(
                    &plugin_root,
                    &loaded,
                    "ui.render",
                    json!({
                        "slot": slot.unwrap_or("plugin_detail"),
                        "telemetry": telemetry,
                        "health": health,
                        "probe_budget_used": budget_used,
                    }),
                )
                .await?;
            let mut view: UiView = serde_json::from_value(raw).context("parse ui.render view")?;
            view.plugin_id = loaded.manifest.id;
            Ok(view)
        }
    }
}

fn account_checkin_view(status: &Value) -> crate::plugin::UiBlock {
    use crate::plugin::{UiBlock, UiKeyValue};
    let mut items = vec![UiKeyValue {
        key: "Automatic check-in".into(),
        value: if status["auto_checkin"] == true {
            "Enabled"
        } else {
            "Disabled"
        }
        .into(),
    }];
    if let Some(time) = status["schedule"]["time"].as_str()
        && let Some(zone) = status["schedule"]["timezone"].as_str()
    {
        items.push(UiKeyValue {
            key: "Scheduled time".into(),
            value: format!("{time} {zone}"),
        });
    }
    for account in status["accounts"].as_array().into_iter().flatten() {
        let key = account["slot"].as_str().unwrap_or_default().to_owned();
        let outcome = account["outcome"].as_str().unwrap_or("No result");
        let state = if account["enabled"] == true {
            outcome
        } else {
            "Disabled"
        };
        let details = [
            account["day"]
                .as_str()
                .filter(|date| !date.is_empty())
                .map(str::to_owned),
            Some(state.to_owned()),
            account["credit"]
                .as_f64()
                .map(|amount| format!("+{amount} credits")),
            account["streak"]
                .as_u64()
                .map(|days| format!("{days} days")),
        ];
        items.push(UiKeyValue {
            key,
            value: details
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" / "),
        });
    }
    UiBlock::KeyValues {
        title: "Account check-in".into(),
        items,
    }
}

pub async fn run_action(
    id: &str,
    action_id: &str,
    params: Value,
) -> anyhow::Result<ActionExecutionResult> {
    run_confirmed_action(id, action_id, params, false).await
}

pub async fn run_confirmed_action(
    id: &str,
    action_id: &str,
    mut params: Value,
    confirmed: bool,
) -> anyhow::Result<ActionExecutionResult> {
    let plugin_root = root()?;
    let loaded = load_plugin(&plugin_root, id)?;
    ensure!(loaded.record.enabled, "native plugin `{id}` is disabled");
    ensure!(
        loaded
            .manifest
            .ui
            .actions
            .iter()
            .any(|action| action.id == action_id),
        "plugin `{id}` does not declare action `{action_id}`"
    );
    if loaded.manifest.schema_version == 2 {
        let action = loaded
            .manifest
            .ui
            .actions
            .iter()
            .find(|a| a.id == action_id)
            .context("undeclared action")?;
        // API 1.1 always confirms dangerous actions; 1.0 legacy extension actions
        // without extensions keep their previous behavior. Unknown activation is
        // treated as 1.1 so it cannot bypass confirmation.
        let requires_confirm = loaded
            .activation()
            .map(|a| a.api.minor >= 1)
            .unwrap_or(true);
        ensure!(
            !action.dangerous
                || (!requires_confirm && loaded.manifest.extensions.is_empty())
                || confirmed,
            "dangerous operation requires --confirm"
        );
        if let Some(Registration::Action { effect, targets }) = loaded
            .manifest
            .extensions
            .iter()
            .find(|e| e.id == action_id)
            .map(|e| &e.kind)
        {
            ensure!(params == json!({}), "unexpected action input");
            Ledger::apply(&plugin_root, &loaded, *effect, targets)?;
            return Ok(ActionExecutionResult {
                plugin_id: id.to_owned(),
                action_id: action_id.to_owned(),
                ok: true,
                message: action.label.clone(),
                data: Some(json!({"committed":true,"stage":"complete"})),
                view: None,
                health_updates: Vec::new(),
            });
        }
        let mut input =
            json!({"action_id":action_id,"operation_id":uuid::Uuid::new_v4().to_string()});
        if action.requires_target_model {
            let target = params
                .as_object_mut()
                .and_then(|v| v.remove("target"))
                .context("action requires an explicit target")?;
            input["target"] = verified_target(
                &loaded,
                target["provider_id"].as_str().context("missing provider")?,
                Some(target["model_id"].as_str().context("missing model")?),
            )?;
        }
        if let Some(schema) = &action.input_schema {
            schema.check(&params)?;
        }
        if let Some(binding) = crate::plugin::negotiation::auth_binding(action)? {
            return negotiated_auth::run(&plugin_root, &loaded, action_id, binding, |url| {
                crate::platform::oauth::open_oauth_url(url)
            })
            .await;
        }
        loaded.activation()?.permits("ui.action@1")?;
        input["input"] = params;
        let raw = SHARED_SIDECAR_POOL
            .call_plugin(&plugin_root, &loaded, "action.run", input)
            .await?;
        let mut wire = raw;
        let object = wire.as_object_mut().context("invalid action response")?;
        object.insert("plugin_id".into(), json!(id));
        object.insert("action_id".into(), json!(action_id));
        object.remove("health_updates");
        if let Some(view) = object.get_mut("view").and_then(Value::as_object_mut) {
            view.insert("plugin_id".into(), json!(id));
        }
        return serde_json::from_value(wire).context("invalid v2 action");
    }
    match loaded.manifest.runtime.kind {
        PluginRuntimeKind::Declarative => run_declarative_action(&plugin_root, &loaded, action_id),
        PluginRuntimeKind::NodeStdio => {
            if id == "workbuddy-proxy" && action_id == "browser_login" {
                return workbuddy_login::run(&plugin_root, &loaded).await;
            }
            let raw = SHARED_SIDECAR_POOL
                .call_plugin(
                    &plugin_root,
                    &loaded,
                    "action.run",
                    json!({
                        "action_id": action_id,
                        "params": params,
                    }),
                )
                .await?;
            let mut result: ActionExecutionResult =
                serde_json::from_value(raw).context("parse action.run result")?;
            result.plugin_id = id.to_owned();
            for record in &mut result.health_updates {
                record.plugin_id = id.to_owned();
            }
            if !result.health_updates.is_empty() {
                let _ = upsert_health_records(&plugin_root, &result.health_updates)?;
            }
            if action_id == "refresh_models" && loaded.manifest.capabilities.provider.is_some() {
                let _ = sync_provider_plugin(id).await;
            }
            Ok(result)
        }
    }
}

pub async fn run_probe(
    plugin_id: &str,
    provider_id: &str,
    model_id: &str,
) -> anyhow::Result<ActionExecutionResult> {
    let plugin_root = root()?;
    let loaded = load_plugin(&plugin_root, plugin_id)?;
    probe::run_probe(&loaded, provider_id, model_id).await
}

pub fn health_snapshot() -> anyhow::Result<Vec<HealthRecord>> {
    let plugin_root = root()?;
    load_health_records(&plugin_root)
}

pub fn mixin_provider_id_for(provider_id: &str) -> String {
    format!("plugin-{provider_id}")
}

pub fn enabled_agent_plugins() -> anyhow::Result<Vec<LoadedPlugin>> {
    let plugin_root = root()?;
    let installed = load_installed_plugins(&plugin_root)?;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for plugin in installed {
        if !plugin.record.enabled {
            continue;
        }
        let Some(agent) = &plugin.manifest.capabilities.agent else {
            continue;
        };
        if crate::gateway_access::agent_id_reserved(&agent.id) {
            tracing::warn!(
                plugin_id = %plugin.manifest.id,
                agent_id = %agent.id,
                "ignoring plugin agent whose id conflicts with a built-in or retired agent"
            );
            continue;
        }
        if !seen.insert(agent.id.clone()) {
            tracing::warn!(
                plugin_id = %plugin.manifest.id,
                agent_id = %agent.id,
                "ignoring duplicate plugin agent id"
            );
            continue;
        }
        out.push(plugin);
    }
    Ok(out)
}

pub fn find_agent_plugin(agent_id: &str) -> anyhow::Result<Option<LoadedPlugin>> {
    resolve_agent_plugin(agent_id, enabled_agent_plugins()?)
}

pub fn find_installed_agent_plugin(agent_id: &str) -> anyhow::Result<Option<LoadedPlugin>> {
    let plugin_root = root()?;
    let installed = load_installed_plugins(&plugin_root)?;
    resolve_agent_plugin(agent_id, installed)
}

fn resolve_agent_plugin(
    agent_id: &str,
    plugins: Vec<LoadedPlugin>,
) -> anyhow::Result<Option<LoadedPlugin>> {
    let mut alias = None;
    let mut ambiguous = false;
    for plugin in plugins {
        let Some(agent) = plugin.manifest.capabilities.agent.as_ref() else {
            continue;
        };
        if agent.id == agent_id {
            return Ok(Some(plugin));
        }
        if agent.aliases.iter().any(|entry| entry == agent_id) {
            ambiguous |= alias.replace(plugin).is_some();
        }
    }
    ensure!(!ambiguous, "agent alias `{agent_id}` is ambiguous");
    Ok(alias)
}

pub async fn plugin_agent_own_models(
    plugin: &LoadedPlugin,
    model: Option<&str>,
) -> anyhow::Result<Vec<crate::plugin::manifest::AgentOwnModel>> {
    let agent = plugin
        .manifest
        .capabilities
        .agent
        .as_ref()
        .context("plugin does not declare an agent")?;
    if plugin.manifest.schema_version != 2 || !plugin.allows("agent.own@1") {
        return Ok(agent.own_models.clone());
    }
    let mut input = json!({"agent_id": agent.id, "model": model});
    if agent.base.is_some() && plugin.allows("agent.base@1") {
        let manifest = crate::clients::frameworks::plugin_agent::manifest_path(
            &agent.id,
            &plugin_agent_state_dir()?,
        )?;
        input["base"] =
            crate::clients::frameworks::plugin_agent::base_projection(agent, &manifest)?;
    }
    let response = SHARED_SIDECAR_POOL
        .call_plugin(&root()?, plugin, "agent.own", input)
        .await?;
    let models: Vec<crate::plugin::manifest::AgentOwnModel> = serde_json::from_value(
        response
            .get("models")
            .cloned()
            .context("agent.own returned no models field")?,
    )
    .context("parse agent.own models")?;
    crate::plugin::manifest::validate_agent_own_models(&models)?;
    Ok(models)
}

pub async fn render_plugin_agent_patches(
    plugin: &LoadedPlugin,
    base: &str,
    models: &[crate::clients::frameworks::FrameworkModel],
) -> anyhow::Result<crate::plugin::RenderedAgentPatches> {
    let plugin_root = root()?;
    let agent = plugin
        .manifest
        .capabilities
        .agent
        .as_ref()
        .with_context(|| {
            format!(
                "plugin `{}` does not declare agent capability",
                plugin.manifest.id
            )
        })?;
    let serialized_models: Vec<Value> = models
        .iter()
        .map(|model| {
            let (protocol, native_endpoints): (_, &[&str]) = match model.protocol {
                crate::provider::ProviderProtocol::OpenAiChat => {
                    ("openai_chat", &["/v1/chat/completions"])
                }
                crate::provider::ProviderProtocol::OpenAiResponses => {
                    ("openai_responses", &["/v1/responses"])
                }
                crate::provider::ProviderProtocol::AnthropicMessages => {
                    ("anthropic_messages", &["/v1/messages"])
                }
                crate::provider::ProviderProtocol::GoogleGemini => ("google_gemini", &[]),
            };
            json!({
                "id": model.id,
                "name": model.name,
                "protocol": protocol,
                "context_window": model.context_window,
                "max_tokens": model.max_tokens,
                "supports_image": model.supports_image,
                "context": model.context_window,
                "output": model.max_tokens,
                "images": model.supports_image,
                "native_endpoints": native_endpoints,
                "efforts": model.efforts,
                "default_effort": model.default_effort,
            })
        })
        .collect();
    let mut input = json!({
        "agent_id": agent.id,
        "base_url": base,
        "base_url_v1": format!("{base}/v1"),
        "provider": crate::CODEX_MIXIN_PROVIDER,
        "client_auth": cfg!(feature = "client-auth"),
        "models": serialized_models,
    });
    if plugin.manifest.schema_version == 2 && agent.base.is_some() && plugin.allows("agent.base@1")
    {
        let manifest = crate::clients::frameworks::plugin_agent::manifest_path(
            &agent.id,
            &plugin_agent_state_dir()?,
        )?;
        input["base"] =
            crate::clients::frameworks::plugin_agent::base_projection(agent, &manifest)?;
    }
    let raw = SHARED_SIDECAR_POOL
        .call_plugin(&plugin_root, plugin, "agent.render_patches", input)
        .await?;
    let rendered: crate::plugin::RenderedAgentPatches =
        serde_json::from_value(raw).context("parse agent.render_patches response")?;
    ensure!(
        rendered.files.len() <= 16,
        "agent.render_patches returned too many config files"
    );
    ensure!(
        !rendered.files.is_empty()
            || !rendered.launch_env.is_empty()
            || !agent.launch_env.is_empty(),
        "agent.render_patches returned no config files or launch_env"
    );
    for file in &rendered.files {
        crate::plugin::validate_agent_file_patch(file)?;
    }
    crate::plugin::validate_agent_launch_env(&rendered.launch_env)?;
    Ok(rendered)
}

fn plugin_agent_state_dir() -> anyhow::Result<std::path::PathBuf> {
    let config_path = std::path::absolute(crate::config::stored_config_path())
        .context("resolve absolute stored config path")?;
    Ok(config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from(".")))
}

fn ensure_agent_disconnected(agent_id: &str, action: &str, plugin_id: &str) -> anyhow::Result<()> {
    let state_dir = plugin_agent_state_dir()?;
    let manifest_path =
        crate::clients::frameworks::plugin_agent::manifest_path(agent_id, &state_dir)?;
    ensure!(
        !manifest_path.exists(),
        "plugin agent `{agent_id}` is still connected; disconnect it before {action} plugin `{plugin_id}`"
    );
    if action != "disabling" {
        ensure!(
            !crate::clients::frameworks::plugin_agent::has_library_items(&manifest_path)?,
            "remove managed library items for agent `{agent_id}` before {action} plugin `{plugin_id}`"
        );
    }
    Ok(())
}

fn resolve_record_agent_id(
    plugin_root: &Path,
    plugin_id: &str,
    record: &InstalledPluginRecord,
) -> Option<String> {
    if let Some(agent_id) = &record.mixin_agent_id {
        return Some(agent_id.clone());
    }
    load_plugin(plugin_root, plugin_id)
        .ok()
        .and_then(|loaded| loaded.manifest.capabilities.agent.map(|agent| agent.id))
}

fn validate_agent_install_conflicts(
    plugin_root: &Path,
    state: &crate::plugin_host::PluginRegistryState,
    plugin_id: &str,
    previous: Option<&InstalledPluginRecord>,
    new_agent_id: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(prev) = previous
        && let Some(old_id) = resolve_record_agent_id(plugin_root, plugin_id, prev)
    {
        ensure_agent_disconnected(&old_id, "upgrading", plugin_id)?;
    }
    let Some(agent_id) = new_agent_id else {
        return Ok(());
    };
    for (other_id, rec) in &state.plugins {
        if other_id == plugin_id {
            continue;
        }
        if resolve_record_agent_id(plugin_root, other_id, rec).as_deref() == Some(agent_id) {
            anyhow::bail!(
                "agent id `{agent_id}` is already claimed by installed plugin `{other_id}`"
            );
        }
    }
    Ok(())
}

fn plugin_owns_provider(
    plugin_root: &Path,
    plugin_id: &str,
    record: &InstalledPluginRecord,
) -> anyhow::Result<bool> {
    if resolve_record_provider_id(plugin_root, plugin_id, record).is_some() {
        return Ok(true);
    }
    Ok(
        crate::config::load_stored_config_read_only()?.is_some_and(|config| {
            config
                .providers
                .iter()
                .any(|p| p.native_plugin_id.as_deref() == Some(plugin_id))
        }),
    )
}

fn remove_plugin_provider_from_config(plugin_id: &str) -> anyhow::Result<()> {
    crate::config::mutate_stored_config(|config| {
        config
            .providers
            .retain(|p| p.native_plugin_id.as_deref() != Some(plugin_id));
        Ok(())
    })
    .with_context(|| format!("remove managed provider for plugin `{plugin_id}` from stored config"))
}

fn resolve_record_provider_id(
    plugin_root: &Path,
    plugin_id: &str,
    record: &InstalledPluginRecord,
) -> Option<String> {
    if let Some(provider_id) = &record.mixin_provider_id {
        return Some(provider_id.clone());
    }
    load_plugin(plugin_root, plugin_id)
        .ok()
        .and_then(|loaded| loaded.manifest.capabilities.provider)
        .map(|cap| mixin_provider_id_for(&cap.provider_id))
}

fn validate_provider_install_conflicts(
    plugin_root: &Path,
    state: &crate::plugin_host::PluginRegistryState,
    plugin_id: &str,
    cap: Option<&crate::plugin::ProviderCapability>,
) -> anyhow::Result<()> {
    let Some(cap) = cap else {
        return Ok(());
    };
    let mixin_provider_id = mixin_provider_id_for(&cap.provider_id);
    for (other_id, rec) in &state.plugins {
        if other_id == plugin_id {
            continue;
        }
        if resolve_record_provider_id(plugin_root, other_id, rec).as_deref()
            == Some(mixin_provider_id.as_str())
        {
            anyhow::bail!(
                "provider id `{mixin_provider_id}` is already claimed by installed plugin `{other_id}`"
            );
        }
    }
    if let Some(config) = crate::config::load_stored_config_read_only()?
        && config
            .providers
            .iter()
            .any(|p| p.id == mixin_provider_id && p.native_plugin_id.as_deref() != Some(plugin_id))
    {
        anyhow::bail!(
            "provider id `{mixin_provider_id}` is already owned by another provider configuration"
        );
    }
    Ok(())
}

fn run_declarative_action(
    plugin_root: &Path,
    loaded: &LoadedPlugin,
    action_id: &str,
) -> anyhow::Result<ActionExecutionResult> {
    match action_id {
        "clear_health" => {
            clear_plugin_health(plugin_root, &loaded.manifest.id)?;
            let telemetry = load_telemetry(plugin_root).unwrap_or_default();
            let health = load_health_records(plugin_root).unwrap_or_default();
            Ok(ActionExecutionResult {
                plugin_id: loaded.manifest.id.clone(),
                action_id: action_id.to_owned(),
                ok: true,
                message: "Cleared plugin health records".to_owned(),
                data: None,
                view: Some(render_declarative_view(loaded, &telemetry, &health)),
                health_updates: Vec::new(),
            })
        }
        "reset_telemetry" => {
            let empty = plugin_host::TelemetryStore::default();
            let path = plugin_root.join("telemetry.json");
            let _ = crate::platform::write_owner_only(&path, &serde_json::to_vec_pretty(&empty)?);
            let health = load_health_records(plugin_root).unwrap_or_default();
            Ok(ActionExecutionResult {
                plugin_id: loaded.manifest.id.clone(),
                action_id: action_id.to_owned(),
                ok: true,
                message: "Reset telemetry counters".to_owned(),
                data: None,
                view: Some(render_declarative_view(loaded, &empty, &health)),
                health_updates: Vec::new(),
            })
        }
        other => Err(anyhow!(
            "unsupported declarative action `{other}` for plugin `{}`",
            loaded.manifest.id
        )),
    }
}

/// Read the plugin's current account catalog without replacing the saved
/// selection. Only declared typed fields are returned, never the raw payload.
pub async fn plugin_models(id: &str) -> anyhow::Result<Vec<PluginModelEntry>> {
    let path = root()?;
    let plugin = load_plugin(&path, id)?;
    ensure!(
        plugin.record.enabled && plugin.manifest.capabilities.provider.is_some(),
        "expected an enabled provider plugin"
    );
    fetch_plugin_models(&path, &plugin).await
}

async fn fetch_plugin_models(
    plugin_root: &Path,
    loaded: &LoadedPlugin,
) -> anyhow::Result<Vec<PluginModelEntry>> {
    if loaded.manifest.runtime.kind != PluginRuntimeKind::NodeStdio {
        return Ok(Vec::new());
    }
    if loaded.manifest.schema_version == 2
        && loaded.activation().is_ok_and(|a| a.api.minor >= 1)
        && loaded.manifest.capabilities.provider.is_none()
    {
        return Ok(Vec::new());
    }
    let raw = SHARED_SIDECAR_POOL
        .call_plugin(plugin_root, loaded, "provider.list_models", if loaded.manifest.schema_version==2 {json!({"provider_id":loaded.manifest.capabilities.provider.as_ref().context("missing provider")?.provider_id})}else{json!({})})
        .await?;
    ensure!(
        loaded.manifest.schema_version == 1 || raw.get("models").is_some(),
        "v2 model response requires models"
    );
    let mut models = raw.get("models").cloned().unwrap_or(raw);
    let wire = loaded.manifest.schema_version == 2 && loaded.allows("provider.wire_policy@1");
    if !wire && let Some(rows) = models.as_array_mut() {
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            row.remove("wire");
        }
    }
    let models: Vec<PluginModelEntry> =
        serde_json::from_value(models).context("parse provider.list_models models")?;
    for m in &models {
        ensure!(
            !m.id.trim().is_empty() && !m.id.chars().any(char::is_control),
            "invalid model id"
        );
        ensure!(
            m.cost
                .values()
                .copied()
                .chain(m.rate)
                .chain(m.rate_was)
                .all(|n| n.is_finite() && n >= 0.0),
            "invalid model pricing"
        );
        if let Some(w) = &m.wire {
            ensure!(
                w.api_path.starts_with('/')
                    && !w.api_path.starts_with("//")
                    && w.api_path.len() <= 2048,
                "invalid relative model endpoint"
            );
        }
    }
    Ok(models)
}

fn into_provider_model(entry: PluginModelEntry) -> ProviderModel {
    ProviderModel {
        protocol: entry.wire.as_ref().map(|w| w.protocol),
        api_path: entry.wire.map(|w| w.api_path),
        id: entry.id,
        display_name: entry.display_name,
        description: entry.description,
        price_type: entry.price_type,
        ratio: entry
            .ratio
            .or_else(|| entry.rate.map(|rate| format!("x{rate}")))
            .or_else(|| (entry.free == Some(true)).then(|| "x0".into())),
        supports_image: entry.supports_image.or_else(|| {
            (!entry.inputs.is_empty()).then(|| entry.inputs.iter().any(|v| v == "image"))
        }),
        supports_function_tools: entry.supports_function_tools,
        supports_tool_search: entry.supports_tool_search,
        supports_web_search: entry.supports_web_search,
        context_window: entry.context_window,
        max_output_tokens: entry.max_output_tokens,
        supports_thinking: entry.supports_thinking,
        ..Default::default()
    }
}

fn quota_row_to_json(
    provider: &ProviderDefinition,
    mut row: QuotaWindowRow,
    include_details: bool,
) -> Value {
    if include_details {
        let details = &mut row.details;
        details.balance = details.balance.filter(|value| *value >= 0.0);
        details.outlasts = details.outlasts.filter(|value| *value >= 0.0);
        details.runs_out = details.runs_out.filter(|value| *value >= 0.0);
        details.marker = details.marker.map(|value| value.clamp(0.0, 100.0));
        if row.remaining.is_none() {
            row.remaining = details.balance;
        }
    }
    let display = if row.label.trim().is_empty() {
        provider.display_name.clone()
    } else {
        format!("{} {}", provider.display_name, row.label)
    };
    // A native plugin reports reset_at in Unix seconds. The desktop and
    // panel share the same RFC 3339 dates as built-in provider quotas.
    let reset_at = row
        .reset_at
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let mut output = json!({
        "provider_id": provider.id,
        "provider_display_name": provider.display_name,
        "display_name": display,
        "quota_id": row.quota_id,
        "label": row.label,
        "currency": row.currency,
        "unit": row.unit,
        "source": "native_plugin",
        "value": row.used,
        "used": row.used,
        "limit": row.limit,
        "remaining": row.remaining,
        "reset_at": reset_at,
        "window_seconds": row.window_seconds,
        "error": row.error,
        "stale_at": Value::Null,
    });
    if include_details
        && let Ok(Value::Object(details)) = serde_json::to_value(row.details)
        && let Some(output) = output.as_object_mut()
    {
        output.extend(details);
    }
    output
}

fn validate_settings_patch(
    manifest: &PluginManifest,
    values: &BTreeMap<String, Value>,
    secrets: &BTreeMap<String, Option<String>>,
) -> anyhow::Result<()> {
    for (key, value) in values {
        let field = manifest
            .settings_schema
            .iter()
            .find(|f| f.key == *key)
            .with_context(|| format!("unknown setting `{key}` for plugin `{}`", manifest.id))?;
        ensure!(
            field.kind != SettingFieldKind::Secret,
            "setting `{key}` is a secret and must be passed via --secret"
        );
        if value.is_null() {
            continue;
        }
        match field.kind {
            SettingFieldKind::Select if manifest.schema_version == 2 => {
                field.validate_selection(value)?;
            }
            SettingFieldKind::Text | SettingFieldKind::Select => {
                ensure!(value.is_string(), "setting `{key}` must be a string");
            }
            SettingFieldKind::Boolean => {
                ensure!(value.is_boolean(), "setting `{key}` must be a boolean");
            }
            SettingFieldKind::Number => {
                ensure!(value.is_number(), "setting `{key}` must be a number");
            }
            SettingFieldKind::StringList => {
                ensure!(
                    value
                        .as_array()
                        .is_some_and(|arr| arr.iter().all(Value::is_string)),
                    "setting `{key}` must be an array of strings"
                );
            }
            SettingFieldKind::Secret => {}
        }
    }
    for key in secrets.keys() {
        let field = manifest
            .settings_schema
            .iter()
            .find(|f| f.key == *key)
            .with_context(|| format!("unknown secret `{key}` for plugin `{}`", manifest.id))?;
        ensure!(
            field.kind == SettingFieldKind::Secret,
            "setting `{key}` is not declared as a secret"
        );
    }
    Ok(())
}

fn matches_terms(entry: &MarketEntry, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {}",
        entry.id,
        entry.name,
        entry.description,
        entry.description_zh.as_deref().unwrap_or("")
    )
    .to_ascii_lowercase();
    terms.iter().all(|term| haystack.contains(term))
}

fn summary_of(loaded: LoadedPlugin) -> InstalledPluginSummary {
    let unavailable_optional = loaded
        .record
        .activation
        .as_ref()
        .map(|a| {
            loaded
                .manifest
                .optional
                .iter()
                .filter(|c| !a.accepted.contains(*c))
                .map(|c| {
                    let why = if !a.api.supports(&loaded.manifest, c) {
                        "unsupported"
                    } else if a.offered.contains(c) {
                        "declined"
                    } else {
                        "not_granted"
                    };
                    (c.clone(), why.to_owned())
                })
                .collect()
        })
        .unwrap_or_default();
    InstalledPluginSummary {
        unavailable_optional,
        activation_stage: if !loaded.record.enabled {
            "disabled"
        } else if loaded
            .record
            .activation
            .as_ref()
            .is_some_and(|a| a.accepted.contains("privacy.detect@1"))
            && plugin_host::extensions::privacy_provider_scope(
                &loaded.manifest,
                &loaded.record.settings,
            )
            .is_ok_and(|scope| scope.is_empty())
        {
            "needs_configuration"
        } else {
            "active"
        }
        .into(),
        compatibility: if loaded.manifest.schema_version == 1 {
            "experimental_legacy"
        } else {
            "stable"
        }
        .into(),
        plugin_api: loaded.record.activation.as_ref().map(|a| a.api),
        activation: loaded.record.activation,
        id: loaded.manifest.id.clone(),
        name: loaded.manifest.name.clone(),
        version: loaded.manifest.version.clone(),
        description: loaded.manifest.description.clone(),
        description_zh: loaded.manifest.description_zh.clone(),
        enabled: loaded.record.enabled,
        source: loaded.record.source,
        installed_at_ms: loaded.record.installed_at_ms,
        kinds: loaded.manifest.kinds.clone(),
        runtime: loaded.manifest.runtime.kind,
        mixin_provider_id: loaded.record.mixin_provider_id,
        manifest: loaded.manifest,
    }
}
