//! Management use cases for Mixin native plugins: official market search,
//! SHA-256 verified installation, per-plugin encrypted secret configuration,
//! fast-path provider model/quota sync, UI view rendering, and budgeted probes.

mod negotiated_auth;
mod probe;
mod workbuddy_login;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, anyhow, ensure};
use serde_json::{Value, json};

use crate::platform::ensure_owner_only_dir;
use crate::plugin::{
    ActionExecutionResult, HealthRecord, InstalledPluginSummary, MarketEntry, NativePluginStatus,
    PluginConfigView, PluginManifest, PluginModelEntry, PluginRuntimeKind, QuotaWindowRow,
    SettingFieldKind, UiView, validate_plugin_id,
};
use crate::plugin_host::{
    self, InstalledPluginRecord, LoadedPlugin, SHARED_SIDECAR_POOL, clear_plugin_health,
    copy_local_plugin_dir, data_dir, download_and_extract_bundle, effective_settings,
    ensure_plugin_node, fetch_market_index, installed_dir, load_health_records,
    load_installed_plugins, load_plugin, load_plugin_secrets, load_state, load_telemetry,
    lock_state, market_url, now_ms, plugin_node, probe_budget_usage, remove_plugin_secrets,
    render_declarative_view, root, save_state, update_plugin_secrets, upsert_health_records,
};
use crate::provider::{
    ProviderDefinition, ProviderModel, ProviderModelSource, ProviderPreset, apply_discovered_models,
};

pub use crate::plugin_host::{DEFAULT_MARKET_URL, set_market_url};

pub async fn status() -> anyhow::Result<NativePluginStatus> {
    let plugin_root = root()?;
    let installed = load_installed_plugins(&plugin_root)?;
    let health = load_health_records(&plugin_root)?;
    let node_ver = plugin_node().await.map(|(_, version)| version);
    let plugins = installed.into_iter().map(summary_of).collect();
    Ok(NativePluginStatus {
        plugin_platform: crate::plugin::negotiation::diagnostics(),
        dropped_observer_events: plugin_host::store::observer_drops(&plugin_root)?,
        market_url: market_url()?,
        node_available: node_ver.is_some(),
        node_version: node_ver,
        plugins,
        health,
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
    ensure!(
        !allow_legacy || grants.is_empty(),
        "legacy downgrade cannot include v2 grants"
    );
    install_impl(
        source,
        grants,
        origins,
        auth_origins,
        credentials,
        allow_legacy,
        None,
    )
    .await
}

pub async fn update(id: &str) -> anyhow::Result<InstalledPluginSummary> {
    let p = load_plugin(&root()?, id)?;
    let stored = &p.record.source;
    let source = stored
        .strip_prefix("market:")
        .or_else(|| stored.strip_prefix("local:"))
        .unwrap_or(stored);
    let a = p.record.activation.as_ref();
    let caps = a
        .map(|v| v.offered.iter().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let origins = a
        .map(|v| v.upstream_origins.iter().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let auth = a
        .map(|v| v.auth_origins.iter().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let creds = a
        .into_iter()
        .flat_map(|v| v.credentials.iter())
        .flat_map(|(method, keys)| keys.iter().map(move |key| format!("{method}:{key}")))
        .collect::<Vec<_>>();
    install_impl(source, &caps, &origins, &auth, &creds, false, Some(&p)).await
}

async fn install_impl(
    source: &str,
    grants: &[String],
    origins: &[String],
    auth_origins: &[String],
    credentials: &[String],
    allow_legacy: bool,
    expected: Option<&LoadedPlugin>,
) -> anyhow::Result<InstalledPluginSummary> {
    let source = source.trim();
    ensure!(!source.is_empty(), "plugin source must not be empty");
    let plugin_root = root()?;
    ensure_owner_only_dir(&plugin_root)?;
    let staging = tempfile::tempdir_in(&plugin_root).context("create plugin staging directory")?;

    let (manifest, resolved_source) = if Path::new(source).is_dir() {
        let src = Path::new(source).to_path_buf();
        let dst = staging.path().to_path_buf();
        let manifest =
            tokio::task::spawn_blocking(move || copy_local_plugin_dir(&src, &dst)).await??;
        (manifest, format!("local:{source}"))
    } else if source.starts_with("http://") || source.starts_with("https://") {
        let manifest = download_and_extract_bundle(source, None, staging.path()).await?;
        (manifest, source.to_owned())
    } else {
        validate_plugin_id(source)?;
        let index = fetch_market_index(&market_url()?).await?;
        let entry = index
            .plugins
            .into_iter()
            .find(|item| item.id == source)
            .with_context(|| {
                format!("plugin `{source}` was not found in the Mixin plugin market")
            })?;
        let negotiated = (!grants.is_empty())
            .then_some(entry.negotiated.as_ref())
            .flatten();
        let (url, digest) = negotiated.map_or((&entry.download_url, &entry.sha256), |art| {
            (&art.download_url, &art.sha256)
        });
        let manifest = download_and_extract_bundle(url, Some(digest), staging.path()).await?;
        if let Some(artifact) = negotiated {
            ensure!(
                manifest.schema_version == 2 && manifest.version == artifact.version,
                "negotiated market artifact metadata mismatch"
            );
        }
        ensure!(
            manifest.id == entry.id,
            "bundle manifest id `{}` does not match market id `{}`",
            manifest.id,
            entry.id
        );
        (manifest, format!("market:{}", entry.id))
    };

    if let Some(p) = expected {
        ensure!(
            p.manifest.id == manifest.id,
            "updated source changed plugin identity"
        );
    }
    let state = load_state(&plugin_root)?;
    let previous = state.plugins.get(&manifest.id).cloned();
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

    let activation = if manifest.schema_version == 2 {
        let offer = crate::plugin::negotiation::offer(
            &manifest,
            grants,
            origins,
            auth_origins,
            credentials,
        )?;
        Some(plugin_host::sidecar::preflight(&plugin_root, staging.path(), &manifest, offer).await?)
    } else {
        ensure!(
            grants.is_empty()
                && origins.is_empty()
                && auth_origins.is_empty()
                && credentials.is_empty(),
            "v1 has no negotiated grants"
        );
        None
    };
    prewarm_node_runtime(&plugin_root, &manifest).await;
    SHARED_SIDECAR_POOL.evict(&manifest.id).await;
    commit_staged_plugin_install(
        &plugin_root,
        staging,
        &manifest,
        resolved_source,
        activation,
        allow_legacy,
        expected,
    )?;
    SHARED_SIDECAR_POOL.evict(&manifest.id).await;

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

fn commit_staged_plugin_install(
    plugin_root: &Path,
    staging: tempfile::TempDir,
    manifest: &PluginManifest,
    resolved_source: String,
    activation: Option<crate::plugin::negotiation::Activation>,
    allow_legacy: bool,
    expected: Option<&LoadedPlugin>,
) -> anyhow::Result<()> {
    let _lock = lock_state(plugin_root)?;
    let mut state = load_state(plugin_root)?;
    let previous = state.plugins.get(&manifest.id).cloned();
    if let Some(p) = expected {
        ensure!(
            previous
                .as_ref()
                .is_some_and(|r| r.activation == p.record.activation
                    && r.installed_at_ms == p.record.installed_at_ms),
            "stale installation during update"
        );
    }
    ensure!(
        allow_legacy
            || manifest.schema_version == 2
            || previous.as_ref().is_none_or(|r| r.activation.is_none()),
        "refusing implicit downgrade"
    );
    let mixin_agent_id = manifest
        .capabilities
        .agent
        .as_ref()
        .map(|cap| cap.id.clone());
    validate_agent_install_conflicts(
        plugin_root,
        &state,
        &manifest.id,
        previous.as_ref(),
        mixin_agent_id.as_deref(),
    )?;
    validate_provider_install_conflicts(
        plugin_root,
        &state,
        &manifest.id,
        manifest.capabilities.provider.as_ref(),
    )?;

    let target_dir = installed_dir(plugin_root, &manifest.id)?;
    let had_previous_provider = previous
        .as_ref()
        .and_then(|prev| prev.mixin_provider_id.as_deref())
        .is_some();
    let mixin_provider_id = manifest
        .capabilities
        .provider
        .as_ref()
        .map(|cap| mixin_provider_id_for(&cap.provider_id));
    let enabled = previous.as_ref().is_none_or(|prev| prev.enabled);
    let record = InstalledPluginRecord {
        activation,
        enabled,
        source: resolved_source,
        installed_at_ms: now_ms(),
        mixin_provider_id,
        mixin_agent_id,
        settings: previous.map(|prev| prev.settings).unwrap_or_default(),
    };
    state.plugins.insert(manifest.id.clone(), record);

    install_dir_with_backup(staging, &target_dir, || {
        ensure_owner_only_dir(&data_dir(plugin_root, &manifest.id)?)?;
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
        save_state(plugin_root, &state)
    })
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
    SHARED_SIDECAR_POOL.evict(id).await;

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
        clear_plugin_health(&plugin_root, id)?;
        let dir = installed_dir(&plugin_root, id)?;
        if dir.exists() {
            fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
        }
    }
    SHARED_SIDECAR_POOL.evict(id).await;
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
        if !enabled && let Some(agent_id) = resolve_record_agent_id(&plugin_root, id, &record) {
            ensure_agent_disconnected(&agent_id, "disabling", id)?;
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
        SHARED_SIDECAR_POOL.evict(id).await;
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
        validate_settings_patch(&loaded.manifest, &values, &secret_updates)?;

        let mut state = load_state(&plugin_root)?;
        let record = state
            .plugins
            .get_mut(id)
            .with_context(|| format!("native plugin `{id}` is not installed"))?;
        if let Some(a) = record.activation.as_mut() {
            a.grant_revision = uuid::Uuid::new_v4().to_string();
        }
        for (key, value) in values {
            if value.is_null() {
                record.settings.remove(&key);
            } else {
                record.settings.insert(key, value);
            }
        }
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

    SHARED_SIDECAR_POOL.evict(id).await;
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
            existing.request_policy.session_affinity_header = cap.session_affinity_header.clone();
            existing.request_policy.request_id_headers = cap.request_id_headers.clone();
            existing.native_plugin_id = Some(id.to_owned());
            existing.enabled = current.record.enabled;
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
    let rows: Vec<QuotaWindowRow> = if let Some(inner) = raw.get("windows") {
        serde_json::from_value(inner.clone()).context("parse provider.fetch_quota windows")?
    } else {
        serde_json::from_value(raw).context("parse provider.fetch_quota rows")?
    };
    Ok(rows
        .into_iter()
        .map(|row| quota_row_to_json(provider, row))
        .collect())
}

pub async fn render_view(id: &str, slot: Option<&str>) -> anyhow::Result<UiView> {
    let plugin_root = root()?;
    let loaded = load_plugin(&plugin_root, id)?;
    if loaded.manifest.schema_version == 2 {
        loaded.check_current(&plugin_root)?;
        loaded.activation()?.permits("ui.view@1")?;
        let slot = slot.unwrap_or("plugin_detail");
        let slot_id = match slot {
            "plugin_detail" => crate::plugin::UiSlot::PluginDetail,
            "quota_wall" => crate::plugin::UiSlot::QuotaWall,
            _ => anyhow::bail!("inactive UI slot"),
        };
        ensure!(
            loaded.manifest.ui.slots.contains(&slot_id),
            "undeclared UI slot"
        );
        if loaded.manifest.runtime.kind == PluginRuntimeKind::Declarative {
            return Ok(render_declarative_view(&loaded, &Default::default(), &[]));
        }
        let raw=SHARED_SIDECAR_POOL.call_plugin(&plugin_root,&loaded,"ui.render",json!({"slot":slot,"supported_blocks":["notice","summary_cards","progress_list","table","key_values","badges","text"]})).await?;
        let mut wire = raw;
        wire.as_object_mut()
            .context("invalid view")?
            .insert("plugin_id".into(), json!(id));
        return serde_json::from_value(wire).context("invalid v2 view");
    }
    let telemetry = load_telemetry(&plugin_root).unwrap_or_default();
    let health = load_health_records(&plugin_root).unwrap_or_default();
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

pub async fn run_action(
    id: &str,
    action_id: &str,
    params: Value,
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
        ensure!(
            !action.requires_target_model,
            "action requires an explicit target"
        );
        let raw=SHARED_SIDECAR_POOL.call_plugin(&plugin_root,&loaded,"action.run",json!({"action_id":action_id,"input":params,"operation_id":uuid::Uuid::new_v4().to_string()})).await?;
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
        if crate::gateway_access::AGENT_VERSION_IDS.contains(&agent.id.as_str()) {
            tracing::warn!(
                plugin_id = %plugin.manifest.id,
                agent_id = %agent.id,
                "ignoring plugin agent whose id conflicts with a built-in agent"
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
    Ok(enabled_agent_plugins()?.into_iter().find(|plugin| {
        plugin
            .manifest
            .capabilities
            .agent
            .as_ref()
            .is_some_and(|agent| agent.id == agent_id)
    }))
}

pub fn find_installed_agent_plugin(agent_id: &str) -> anyhow::Result<Option<LoadedPlugin>> {
    let plugin_root = root()?;
    let installed = load_installed_plugins(&plugin_root)?;
    Ok(installed.into_iter().find(|plugin| {
        plugin
            .manifest
            .capabilities
            .agent
            .as_ref()
            .is_some_and(|agent| agent.id == agent_id)
    }))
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
            let protocol = match model.protocol {
                crate::provider::ProviderProtocol::OpenAiChat => "openai_chat",
                crate::provider::ProviderProtocol::OpenAiResponses => "openai_responses",
                crate::provider::ProviderProtocol::AnthropicMessages => "anthropic_messages",
                crate::provider::ProviderProtocol::GoogleGemini => "google_gemini",
            };
            json!({
                "id": model.id,
                "name": model.name,
                "protocol": protocol,
                "context_window": model.context_window,
                "max_tokens": model.max_tokens,
                "supports_image": model.supports_image,
                "efforts": model.efforts,
                "default_effort": model.default_effort,
            })
        })
        .collect();
    let raw = SHARED_SIDECAR_POOL
        .call_plugin(
            &plugin_root,
            plugin,
            "agent.render_patches",
            json!({
                "agent_id": agent.id,
                "base_url": base,
                "base_url_v1": format!("{base}/v1"),
                "provider": crate::CODEX_MIXIN_PROVIDER,
                "client_auth": cfg!(feature = "client-auth"),
                "models": serialized_models,
            }),
        )
        .await?;
    let rendered: crate::plugin::RenderedAgentPatches =
        serde_json::from_value(raw).context("parse agent.render_patches response")?;
    ensure!(
        rendered.files.len() <= 16,
        "agent.render_patches returned too many config files"
    );
    ensure!(
        !rendered.files.is_empty() || !rendered.launch_env.is_empty(),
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

async fn fetch_plugin_models(
    plugin_root: &Path,
    loaded: &LoadedPlugin,
) -> anyhow::Result<Vec<PluginModelEntry>> {
    if loaded.manifest.runtime.kind != PluginRuntimeKind::NodeStdio {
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
        context_window: entry.context_window,
        max_output_tokens: entry.max_output_tokens,
        supports_thinking: entry.supports_thinking,
        ..Default::default()
    }
}

fn quota_row_to_json(provider: &ProviderDefinition, row: QuotaWindowRow) -> Value {
    let display = if row.label.trim().is_empty() {
        provider.display_name.clone()
    } else {
        format!("{} {}", provider.display_name, row.label)
    };
    json!({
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
        "reset_at": row.reset_at,
        "window_seconds": row.window_seconds,
        "error": row.error,
        "stale_at": Value::Null,
    })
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
                    let why = if !crate::plugin::negotiation::SUPPORTED.contains(&c.as_str()) {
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
        activation_stage: if loaded.record.enabled {
            "active"
        } else {
            "disabled"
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
