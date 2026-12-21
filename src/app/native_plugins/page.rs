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
use base64::Engine as _;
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
const MAX_PAGE_OPTIONS_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum PageError {
    #[error("stale_revision: plugin page revision is no longer active")]
    StaleRevision,
    #[error("options_too_large: page options exceed 64 KiB")]
    OptionsTooLarge,
    #[error("capability_denied: {0} is not active")]
    CapabilityDenied(&'static str),
}

struct PageAssets {
    html: String,
    styles: Vec<String>,
    scripts: Vec<String>,
}

/// `plugin page <ID>`: packaged page sources plus effective non-secret options.
pub fn page(id: &str) -> anyhow::Result<Value> {
    page_document(id, None)
}

pub fn page_panel(id: &str, panel: &str) -> anyhow::Result<Value> {
    validate_plugin_id(panel)?;
    page_document(id, Some(panel))
}

fn page_document(id: &str, panel: Option<&str>) -> anyhow::Result<Value> {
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
    let page = find_window_part(&loaded.manifest, panel)?;
    let assets = read_page_assets(&loaded.dir, page)?;
    let options = declared_page_options(&loaded.manifest, &loaded.record.settings);
    let permissions: Vec<String> = activation.accepted.iter().cloned().collect();
    let mut result = json!({
        "id": loaded.manifest.id,
        "title": &page.title,
        "html": assets.html,
        "styles": assets.styles,
        "scripts": assets.scripts,
        "options": options,
        "revision": page_revision(activation),
        "permissions": permissions,
    });
    if panel.is_none() && !page.page_actions.is_empty() {
        result["actions"] = json!(page.page_actions);
    }
    if panel.is_none()
        && loaded.allows("ui.page.service@1")
        && let Some(service) = &page.service
    {
        result["service"] = json!(service.methods);
    }
    Ok(result)
}

fn find_window_part<'a>(
    manifest: &'a PluginManifest,
    panel: Option<&str>,
) -> anyhow::Result<&'a UiPageSpec> {
    match panel {
        Some(id) => manifest
            .ui
            .panels
            .iter()
            .find(|panel| panel.id == id)
            .map(|panel| &panel.page)
            .context("plugin panel is not declared"),
        None => manifest
            .ui
            .page
            .as_ref()
            .context("plugin does not declare ui.page"),
    }
}

pub fn page_list() -> anyhow::Result<Value> {
    let plugin_root = root()?;
    let mut entries = crate::plugin_host::load_installed_plugins(&plugin_root)?;
    entries.sort_by(|a, b| {
        a.record
            .installed_at_ms
            .cmp(&b.record.installed_at_ms)
            .then_with(|| a.manifest.id.cmp(&b.manifest.id))
    });
    let mut replacements = BTreeSet::new();
    let mut pages = Vec::new();
    let mut panels = Vec::new();
    for plugin in entries.into_iter().filter(|plugin| {
        plugin.record.enabled && plugin.manifest.schema_version == 2 && plugin.allows("ui.page@1")
    }) {
        let Some(activation) = plugin.record.activation.as_ref() else {
            continue;
        };
        let revision = page_revision(activation);
        if let Some(page) = &plugin.manifest.ui.page {
            let replaces = page.replaces.as_ref().filter(|target| {
                plugin.allows("ui.page.replace@1") && replacements.insert((*target).clone())
            });
            pages.push(json!({"id": plugin.manifest.id, "title": page.title, "replaces": replaces, "revision": revision, "actions": page.page_actions}));
        }
        for panel in &plugin.manifest.ui.panels {
            let provider = plugin
                .manifest
                .capabilities
                .provider
                .as_ref()
                .map(|provider| &provider.provider_id);
            panels.push(json!({"id": plugin.manifest.id, "panel": panel.id, "title": panel.page.title, "slot": panel.slot, "revision": revision, "provider": provider}));
        }
    }
    Ok(json!({"pages": pages, "panels": panels}))
}

/// Read a single manifest-listed package asset into the isolated page.
pub fn page_asset(
    id: &str,
    revision: &str,
    asset: &str,
    panel: Option<&str>,
) -> anyhow::Result<Value> {
    validate_plugin_id(id)?;
    validate_relative_plugin_path(asset)?;
    let plugin_root = root()?;
    let _lock = lock_state(&plugin_root)?;
    let loaded = load_plugin_for_page(&plugin_root, id)?;
    ensure_page_revision(&loaded, &plugin_root, revision)?;
    ensure!(
        find_window_part(&loaded.manifest, panel)?
            .assets
            .iter()
            .any(|path| path == asset),
        "asset is not declared by the plugin page"
    );
    let mut remaining = MAX_PAGE_TOTAL_BYTES;
    let bytes = read_page_asset_bytes(&loaded.dir, asset, &mut remaining)?;
    let kind = match Path::new(asset)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "js" | "mjs" => "text/javascript",
        "css" => "text/css",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    };
    Ok(json!({"type": kind, "base64": base64::engine::general_purpose::STANDARD.encode(bytes)}))
}

pub async fn page_service(
    id: &str,
    revision: &str,
    method: &str,
    input: Value,
) -> anyhow::Result<Value> {
    validate_plugin_id(id)?;
    validate_plugin_id(method)?;
    let plugin_root = root()?;
    let loaded = load_plugin_for_page(&plugin_root, id)?;
    ensure_page_revision(&loaded, &plugin_root, revision)?;
    ensure!(
        loaded.allows("ui.page.service@1"),
        PageError::CapabilityDenied("ui.page.service@1")
    );
    let spec = find_window_part(&loaded.manifest, None)?
        .service
        .as_ref()
        .context("plugin page declares no service")?;
    ensure!(
        spec.methods.iter().any(|name| name == method),
        "page service method is not declared"
    );
    let result = crate::plugin_host::SHARED_SIDECAR_POOL
        .call_plugin(
            &plugin_root,
            &loaded,
            "page.service",
            json!({"method": method, "params": input}),
        )
        .await?;
    let current = load_plugin_for_page(&plugin_root, id)?;
    ensure_page_revision(&current, &plugin_root, revision)?;
    Ok(result)
}

/// `plugin page-read <ID> --name ... --params-json ... --revision ...`.
pub fn page_read(id: &str, name: &str, params: &Value, revision: &str) -> anyhow::Result<Value> {
    validate_plugin_id(id)?;
    let params = params
        .as_object()
        .context("page read params must be a JSON object")?;
    let capability = match name {
        "usage:summary" => "host.read.usage_summary@1",
        "usage:day" => "host.read.usage_day@1",
        "providers:list" => "host.read.providers_list@1",
        _ => anyhow::bail!("unsupported host.read name: {name}"),
    };
    let plugin_root = root()?;
    {
        let _lock = lock_state(&plugin_root)?;
        let loaded = load_plugin_for_page(&plugin_root, id)?;
        ensure_page_revision(&loaded, &plugin_root, revision)?;
        ensure!(
            loaded.allows(capability),
            PageError::CapabilityDenied(capability)
        );
    }
    let result = match name {
        "usage:summary" => usage_summary(page_param(params, "period")?.unwrap_or("today")),
        "usage:day" => super::page_day::usage_day(
            page_param(params, "date")?,
            page_param(params, "from")?,
            page_param(params, "tz")?,
            page_param(params, "currency")?,
            params.get("rate"),
        ),
        _ => Ok(json!(
            page_providers()?
                .into_iter()
                .map(|(id, (name, key))| {
                    let mut provider = json!({"id": id, "name": name});
                    if let Some(icon) = page_icon(key) {
                        provider["icon"] = icon;
                    }
                    provider
                })
                .collect::<Vec<_>>()
        )),
    }?;
    // A read can race with enable, disable, removal or an installation update.
    let _lock = lock_state(&plugin_root)?;
    let loaded = load_plugin_for_page(&plugin_root, id)?;
    ensure_page_revision(&loaded, &plugin_root, revision)?;
    Ok(result)
}

fn page_param<'a>(
    params: &'a serde_json::Map<String, Value>,
    name: &str,
) -> anyhow::Result<Option<&'a str>> {
    params
        .get(name)
        .map(|value| {
            value
                .as_str()
                .with_context(|| format!("page read param `{name}` must be a string"))
        })
        .transpose()
}

pub(super) fn page_providers() -> anyhow::Result<BTreeMap<String, (String, &'static str)>> {
    let mut providers = BTreeMap::new();
    // The typed config includes secrets. Return only the two display fields
    // and keep parsing errors out of the page response.
    if let Some(config) = crate::config::load_stored_config_read_only()
        .map_err(|_| anyhow!("cannot read provider list"))?
    {
        for provider in config.providers {
            let icon = crate::provider::spec_for(provider.preset_id.as_deref()).icon;
            providers.insert(provider.id, (provider.display_name, icon));
        }
    }
    Ok(providers)
}

pub(super) fn page_icon(key: &str) -> Option<Value> {
    macro_rules! logo {
        ($group:literal, $key:literal) => {
            include_bytes!(concat!(
                "../../../desktop/assets/",
                $group,
                "/",
                $key,
                ".svg"
            ))
        };
    }
    let data: &[u8] = match key {
        "agy" => logo!("agents", "agy"),
        "aws" => logo!("providers", "aws"),
        "baidu" => logo!("providers", "baidu"),
        "claude" => logo!("providers", "claude"),
        "claude-desktop" => logo!("agents", "claude-desktop"),
        "codex" => logo!("agents", "codex"),
        "copilot" => logo!("agents", "copilot"),
        "deepseek" => logo!("providers", "deepseek"),
        "dsh" => logo!("agents", "dsh"),
        "gemini" => logo!("agents", "gemini"),
        "kiro" => logo!("providers", "kiro"),
        "openai" => logo!("providers", "openai"),
        "opencode" => logo!("providers", "opencode"),
        "openrouter" => logo!("providers", "openrouter"),
        "pi" => logo!("agents", "pi"),
        _ => return None,
    };
    Some(
        json!({"src": format!("data:image/svg+xml;base64,{}", base64::engine::general_purpose::STANDARD.encode(data))}),
    )
}

fn usage_summary(period: &str) -> anyhow::Result<Value> {
    let (period, days) = USAGE_SUMMARY_PERIODS
        .iter()
        .copied()
        .find(|(candidate, _)| *candidate == period)
        .context("period must be today, 7d or 30d")?;
    let state_dir = crate::config::stored_config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let summary = crate::usage::daily_usage_summary(&state_dir, days)
        .map_err(|_| anyhow!("cannot read usage summary"))?;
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
pub fn page_options(id: &str, revision: &str, values_json: Option<&str>) -> anyhow::Result<Value> {
    validate_plugin_id(id)?;
    let plugin_root = root()?;
    let _lock = lock_state(&plugin_root)?;
    let loaded = load_plugin_for_page(&plugin_root, id)?;
    ensure_page_revision(&loaded, &plugin_root, revision)?;
    let Some(values_json) = values_json else {
        return Ok(serde_json::to_value(declared_page_options(
            &loaded.manifest,
            &loaded.record.settings,
        ))?);
    };
    ensure!(
        values_json.len() <= MAX_PAGE_OPTIONS_BYTES,
        PageError::OptionsTooLarge
    );
    let raw: Value = serde_json::from_str(values_json).context("parse --values-json object")?;
    let values = raw
        .as_object()
        .context("--values-json must be a JSON object")?;
    // Enforced independently of the granted capability: older activations may
    // still carry ui.page.options@1.
    ensure!(
        loaded.manifest.capabilities.provider.is_none(),
        "provider plugin settings cannot be changed from a plugin page; change them through host config so the provider and authorization revision refresh"
    );
    ensure!(
        loaded.allows("ui.page.options@1"),
        PageError::CapabilityDenied("ui.page.options@1")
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
                Err(PageError::StaleRevision.into())
            }
        }
    }
}

fn ensure_page_revision(
    loaded: &LoadedPlugin,
    plugin_root: &Path,
    revision: &str,
) -> anyhow::Result<()> {
    let activation = loaded.activation().map_err(|_| PageError::StaleRevision)?;
    ensure!(
        revision == page_revision(activation),
        PageError::StaleRevision
    );
    ensure!(
        loaded.manifest.schema_version == 2
            && loaded.record.enabled
            && (loaded.manifest.ui.page.is_some() || !loaded.manifest.ui.panels.is_empty())
            && loaded.allows("ui.page@1")
            && loaded.check_current(plugin_root).is_ok(),
        PageError::StaleRevision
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
    let bytes = read_page_asset_bytes(dir, relative, remaining)?;
    String::from_utf8(bytes)
        .with_context(|| format!("ui.page asset is not valid UTF-8: {relative}"))
}

fn read_page_asset_bytes(
    dir: &Path,
    relative: &str,
    remaining: &mut u64,
) -> anyhow::Result<Vec<u8>> {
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
    Ok(bytes)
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
