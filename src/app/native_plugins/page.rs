//! Read-only host data for plugin-packaged static pages (`ui.page`).
//!
//! Pages never get filesystem access: the host resolves package-relative
//! HTML/CSS/JS assets, enforces size and UTF-8 limits, and exposes a narrow
//! set of read/option operations guarded by the page revision.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, ensure};
use serde_json::{Value, json};

use crate::plugin::manifest::UiPageSpec;
use crate::plugin::negotiation::{self, AuthBinding};
use crate::plugin::{
    PluginManifest, SettingField, SettingFieldKind, validate_plugin_id,
    validate_relative_plugin_path,
};
use crate::plugin_host::{LoadedPlugin, load_plugin, load_state, lock_state, root, save_state};

/// Combined decoded byte ceiling for a page's HTML, styles and scripts.
const MAX_PAGE_TOTAL_BYTES: u64 = 256 * 1024;
/// Mirrors `USAGE_SUMMARY_PERIODS` used by the host.read sidecar bridge.
const USAGE_SUMMARY_PERIODS: [(&str, u64); 3] = [("today", 1), ("7d", 7), ("30d", 30)];
/// Bounds for non-secret option values edited from a page form.
const MAX_PAGE_OPTION_TEXT_BYTES: usize = 4096;
const MAX_PAGE_OPTION_LIST_ITEMS: usize = 64;

struct PageAssets {
    html: String,
    styles: Vec<String>,
    scripts: Vec<String>,
}

/// `plugin page <ID>`: packaged page sources plus effective non-secret options.
pub fn page(id: &str) -> anyhow::Result<Value> {
    validate_plugin_id(id)?;
    let plugin_root = root()?;
    let loaded = load_plugin(&plugin_root, id)?;
    ensure!(
        loaded.manifest.schema_version == 2,
        "ui.page requires schema_version 2"
    );
    let _guard = loaded.effect_guard(&plugin_root)?;
    let activation = loaded.activation()?;
    ensure!(loaded.allows("ui.page@1"), "ui.page@1 is not active");
    let page = loaded
        .manifest
        .ui
        .page
        .as_ref()
        .context("plugin does not declare ui.page")?;
    let assets = read_page_assets(&loaded.dir, page)?;
    let options = declared_page_options(&loaded.manifest, &loaded.record.settings);
    let permissions: Vec<String> = activation.accepted.iter().cloned().collect();
    Ok(json!({
        "id": loaded.manifest.id,
        "title": &page.title,
        "html": assets.html,
        "styles": assets.styles,
        "scripts": assets.scripts,
        "options": options,
        "revision": page_revision(activation),
        "permissions": permissions,
    }))
}

/// `plugin page-read <ID> --name usage:summary --period ... --revision ...`.
pub fn page_read(id: &str, name: &str, period: &str, revision: &str) -> anyhow::Result<Value> {
    validate_plugin_id(id)?;
    ensure!(
        name == "usage:summary",
        "unsupported host.read name: {name}"
    );
    let (period, days) = USAGE_SUMMARY_PERIODS
        .iter()
        .copied()
        .find(|(candidate, _)| *candidate == period)
        .context("period must be today, 7d or 30d")?;
    let plugin_root = root()?;
    {
        let _lock = lock_state(&plugin_root)?;
        let loaded = load_plugin_for_page(&plugin_root, id)?;
        ensure_page_revision(&loaded, &plugin_root, revision)?;
        ensure!(
            loaded.allows("host.read.usage_summary@1"),
            "host.read.usage_summary@1 is not active"
        );
    }
    let state_dir = crate::config::stored_config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let summary = crate::usage::daily_usage_summary(&state_dir, days)?;
    // The usage query can take long enough for an update, disable or removal to
    // land meanwhile; re-check the page revision before returning any data.
    {
        let _lock = lock_state(&plugin_root)?;
        let loaded = load_plugin_for_page(&plugin_root, id)?;
        ensure_page_revision(&loaded, &plugin_root, revision)?;
    }
    let models: Vec<Value> = summary
        .models
        .iter()
        .map(|row| {
            json!({
                "model": row.model,
                "calls": row.calls,
                "errors": row.errors,
                "input": row.input,
                "output": row.output,
                "cacheRead": row.cache_read,
                "cost": row.cost,
                "unpricedRequests": row.unpriced_requests
            })
        })
        .collect();
    Ok(json!({
        "period": period,
        "since": summary.since_ms,
        "calls": summary.calls,
        "errors": summary.errors,
        "input": summary.input,
        "output": summary.output,
        "cacheRead": summary.cache_read,
        "cost": summary.cost,
        "unpricedRequests": summary.unpriced_requests,
        "totalModels": summary.total_models,
        "truncated": summary.truncated,
        "models": models
    }))
}

/// `plugin page-options <ID> --revision ... --values-json ...`.
///
/// Updates only declared non-secret settings. The page revision deliberately
/// remains valid for the same installation and grant; update/disable/remove
/// change the activation and invalidate it. Provider plugin pages are always
/// read-only here because their settings can affect authorization or outbound
/// requests; those settings change through the host config flow, which
/// refreshes the provider and the authorization revision.
pub fn page_options(id: &str, revision: &str, values_json: &str) -> anyhow::Result<Value> {
    validate_plugin_id(id)?;
    let raw: Value = serde_json::from_str(values_json).context("parse --values-json object")?;
    let values = raw
        .as_object()
        .context("--values-json must be a JSON object")?;
    let plugin_root = root()?;
    let _lock = lock_state(&plugin_root)?;
    let loaded = load_plugin_for_page(&plugin_root, id)?;
    ensure_page_revision(&loaded, &plugin_root, revision)?;
    // Enforced independently of the granted capability: older activations may
    // still carry ui.page.options@1.
    ensure!(
        loaded.manifest.capabilities.provider.is_none(),
        "provider plugin settings cannot be changed from a plugin page; change them through host config so the provider and authorization revision refresh"
    );
    ensure!(
        loaded.allows("ui.page.options@1"),
        "ui.page.options@1 is not active"
    );
    for (key, value) in values {
        ensure!(
            !is_host_bound_setting(&loaded.manifest, key),
            "setting `{key}` is host-managed and cannot be changed from a plugin page"
        );
        validate_page_option(&loaded.manifest, key, value)?;
    }
    let mut state = load_state(&plugin_root)?;
    let record = state
        .plugins
        .get_mut(id)
        .with_context(|| format!("native plugin `{id}` is not installed"))?;
    for (key, value) in values {
        if value.is_null() {
            record.settings.remove(key);
        } else {
            record.settings.insert(key.clone(), value.clone());
        }
    }
    crate::plugin_host::extensions::validate_settings(&loaded.manifest, &record.settings)?;
    let effective = declared_page_options(&loaded.manifest, &record.settings);
    save_state(&plugin_root, &state)?;
    Ok(serde_json::to_value(effective)?)
}

/// Effective values restricted to settings the current manifest declares as
/// non-secret. Stored leftovers from removed or renamed fields stay hidden.
fn declared_page_options(
    manifest: &PluginManifest,
    stored: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut options = BTreeMap::new();
    for field in &manifest.settings_schema {
        if field.kind == SettingFieldKind::Secret {
            continue;
        }
        if let Some(value) = stored.get(&field.key) {
            options.insert(field.key.clone(), value.clone());
        } else if let Some(default) = &field.default {
            options.insert(field.key.clone(), default.clone());
        }
    }
    options
}

/// Settings the host itself interprets for credential selection, redaction,
/// routing or health policy. Changing them through `plugin config` rotates the
/// grant revision; a static page must not bypass that authorization boundary.
fn is_host_bound_setting(manifest: &PluginManifest, key: &str) -> bool {
    let bound_by_declarative = manifest
        .declarative
        .as_ref()
        .is_some_and(|spec| spec.setting_bindings.values().any(|setting| setting == key));
    bound_by_declarative || credential_selector_keys(manifest).contains(key)
}

fn credential_selector_keys(manifest: &PluginManifest) -> BTreeSet<String> {
    let mut purposes: Vec<&str> = Vec::new();
    if let Some(purpose) = manifest
        .capabilities
        .provider
        .as_ref()
        .and_then(|provider| provider.credential_purpose.as_deref())
    {
        purposes.push(purpose);
    }
    for keys in manifest.permissions.credentials.values() {
        purposes.extend(keys.iter().map(String::as_str));
    }
    let mut selectors: BTreeSet<String> =
        purposes.into_iter().filter_map(purpose_selector).collect();
    for action in &manifest.ui.actions {
        let Ok(Some(binding)) = negotiation::auth_binding(action) else {
            continue;
        };
        let purpose = match binding {
            AuthBinding::AuthBrowser { purpose, .. } | AuthBinding::AuthRefresh { purpose } => {
                Some(purpose)
            }
            AuthBinding::SyncModels => None,
        };
        if let Some(selector) = purpose.as_deref().and_then(purpose_selector) {
            selectors.insert(selector);
        }
    }
    selectors
}

fn purpose_selector(purpose: &str) -> Option<String> {
    let (_, rest) = purpose.split_once('{')?;
    let (selector, _) = rest.split_once('}')?;
    Some(selector.to_owned())
}

fn page_revision(activation: &negotiation::Activation) -> String {
    format!(
        "{}:{}",
        activation.install_revision, activation.grant_revision
    )
}

fn load_plugin_for_page(plugin_root: &Path, id: &str) -> anyhow::Result<LoadedPlugin> {
    match load_plugin(plugin_root, id) {
        Ok(loaded) => Ok(loaded),
        Err(error) => {
            let installed = load_state(plugin_root)
                .map(|state| state.plugins.contains_key(id))
                .unwrap_or(true);
            if installed {
                Err(error)
            } else {
                Err(anyhow!(
                    "stale_revision: plugin `{id}` is no longer installed"
                ))
            }
        }
    }
}

fn ensure_page_revision(
    loaded: &LoadedPlugin,
    plugin_root: &Path,
    revision: &str,
) -> anyhow::Result<()> {
    let activation = loaded
        .activation()
        .map_err(|_| anyhow!("stale_revision: plugin page revision is not available"))?;
    ensure!(
        revision == page_revision(activation),
        "stale_revision: plugin page revision no longer matches"
    );
    ensure!(
        loaded.manifest.schema_version == 2
            && loaded.record.enabled
            && loaded.check_current(plugin_root).is_ok(),
        "stale_revision: plugin page revision is no longer active"
    );
    Ok(())
}

fn read_page_assets(dir: &Path, page: &UiPageSpec) -> anyhow::Result<PageAssets> {
    let mut remaining = MAX_PAGE_TOTAL_BYTES;
    let html = read_page_asset(dir, &page.html, &mut remaining)?;
    let mut styles = Vec::with_capacity(page.styles.len());
    for style in &page.styles {
        styles.push(read_page_asset(dir, style, &mut remaining)?);
    }
    let mut scripts = Vec::with_capacity(page.scripts.len());
    for script in &page.scripts {
        scripts.push(read_page_asset(dir, script, &mut remaining)?);
    }
    Ok(PageAssets {
        html,
        styles,
        scripts,
    })
}

fn read_page_asset(dir: &Path, relative: &str, remaining: &mut u64) -> anyhow::Result<String> {
    validate_relative_plugin_path(relative)?;
    let mut current = dir.to_path_buf();
    let parts: Vec<&str> = relative.split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        let metadata = fs::symlink_metadata(&current)
            .with_context(|| format!("read ui.page asset `{relative}`"))?;
        ensure!(
            !metadata.file_type().is_symlink(),
            "ui.page asset must not be a symbolic link: {relative}"
        );
        if index + 1 == parts.len() {
            ensure!(
                metadata.is_file(),
                "ui.page asset must be a regular file: {relative}"
            );
        } else {
            ensure!(
                metadata.is_dir(),
                "ui.page asset directory is invalid: {relative}"
            );
        }
    }
    let file =
        fs::File::open(&current).with_context(|| format!("open ui.page asset `{relative}`"))?;
    let mut bytes = Vec::new();
    file.take(remaining.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("read ui.page asset `{relative}`"))?;
    let size = bytes.len() as u64;
    ensure!(
        size <= *remaining,
        "ui.page assets exceed {MAX_PAGE_TOTAL_BYTES} bytes in total"
    );
    *remaining -= size;
    String::from_utf8(bytes)
        .with_context(|| format!("ui.page asset is not valid UTF-8: {relative}"))
}

fn validate_page_option(manifest: &PluginManifest, key: &str, value: &Value) -> anyhow::Result<()> {
    let field: &SettingField = manifest
        .settings_schema
        .iter()
        .find(|field| field.key == key)
        .with_context(|| format!("unknown setting `{key}` for plugin `{}`", manifest.id))?;
    ensure!(
        field.kind != SettingFieldKind::Secret,
        "setting `{key}` is a secret and cannot be changed from a plugin page"
    );
    if value.is_null() {
        return Ok(());
    }
    match field.kind {
        SettingFieldKind::Boolean => {
            ensure!(value.is_boolean(), "setting `{key}` must be a boolean");
        }
        SettingFieldKind::Number => {
            ensure!(value.is_number(), "setting `{key}` must be a number");
        }
        SettingFieldKind::Text => {
            let text = value
                .as_str()
                .with_context(|| format!("setting `{key}` must be a string"))?;
            ensure!(
                text.len() <= MAX_PAGE_OPTION_TEXT_BYTES,
                "setting `{key}` exceeds {MAX_PAGE_OPTION_TEXT_BYTES} bytes"
            );
        }
        SettingFieldKind::Select => {
            let text = value
                .as_str()
                .with_context(|| format!("setting `{key}` must be a string"))?;
            ensure!(
                field.options.iter().any(|option| option.value == text),
                "setting `{key}` must be one of the declared options"
            );
        }
        SettingFieldKind::StringList => {
            let items = value
                .as_array()
                .with_context(|| format!("setting `{key}` must be an array of strings"))?;
            ensure!(
                items.len() <= MAX_PAGE_OPTION_LIST_ITEMS,
                "setting `{key}` has too many items"
            );
            for item in items {
                let text = item
                    .as_str()
                    .with_context(|| format!("setting `{key}` must be an array of strings"))?;
                ensure!(
                    text.len() <= MAX_PAGE_OPTION_TEXT_BYTES,
                    "setting `{key}` item exceeds {MAX_PAGE_OPTION_TEXT_BYTES} bytes"
                );
            }
        }
        SettingFieldKind::Secret => {}
    }
    Ok(())
}
