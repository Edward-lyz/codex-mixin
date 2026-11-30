//! Package and account operations for the Mixin-managed Pi profile.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::path::Path;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::application::error::OperationError;
use crate::pi_plugins::{
    self, PI_BRIDGE_PLACEHOLDER_URL, PI_BRIDGE_PROVIDER_ID, PI_PACKAGE, SHARED_BRIDGE,
    is_managed_provider,
};
use crate::platform::{self, agent_cli};
use crate::provider::{
    ModelDiscoveryChanges, ProviderModel, ProviderModelSource, ProviderPreset, ProviderProtocol,
    apply_discovered_models,
};

mod market;
pub use market::{MarketPackage, search};

pub use crate::pi_plugins::npm_registry;

const INTERACTION_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_INTERACTION_LINE: usize = 1024 * 1024;

/// Structured input and progress for a single CLI-driven Pi interaction.
pub struct Interaction<'a> {
    pub replies: mpsc::Receiver<anyhow::Result<Value>>,
    pub on_event: &'a mut dyn FnMut(Value) -> anyhow::Result<()>,
}

#[derive(Serialize, Deserialize)]
pub struct PluginInfo {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub homepage: Option<String>,
    #[serde(skip_deserializing)]
    pub readme: Option<String>,
}

#[derive(Serialize)]
pub struct Status {
    pub node_available: bool,
    pub node_version: Option<String>,
    pub runtime_initialized: bool,
    pub pi_version: Option<String>,
    pub installed_packages: Vec<String>,
    pub discovered_providers: Vec<String>,
    pub provider_details: Vec<PluginProvider>,
    pub discovered_models: Vec<String>,
    pub commands: Vec<PluginCommand>,
    pub bridge_error: Option<String>,
    pub extension_errors: usize,
    pub npm_registry: String,
    pub npm_registry_choices: Vec<String>,
    pub latest_pi_version: Option<String>,
    pub pi_update_error: Option<String>,
    pub pi_update_available: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginProvider {
    pub id: String,
    #[serde(default)]
    pub mixin_provider_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub package: Option<String>,
    #[serde(default)]
    pub auth_status: String,
    #[serde(default)]
    pub using_oauth: bool,
    #[serde(default)]
    pub model_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginCommandArgument {
    pub value: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginCommand {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub package: Option<String>,
    #[serde(default)]
    pub arguments: Vec<PluginCommandArgument>,
}

#[derive(Deserialize)]
struct Settings {
    #[serde(default)]
    packages: Vec<PackageSource>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PackageSource {
    Direct(String),
    Filtered { source: String },
}

#[derive(Deserialize)]
struct BridgeCatalog {
    extension_errors: usize,
    data: Vec<PiModel>,
}

#[derive(Deserialize)]
struct BridgeHealth {
    providers: Vec<String>,
    #[serde(default)]
    provider_details: Vec<PluginProvider>,
    #[serde(default)]
    commands: Vec<PluginCommand>,
}

#[derive(Deserialize)]
struct PiModel {
    id: String,
    provider: String,
    #[serde(default)]
    provider_display_name: Option<String>,
    #[serde(default)]
    package: Option<String>,
    name: String,
    context_window: Option<u64>,
    max_tokens: Option<u64>,
    reasoning: Option<bool>,
    supports_image: Option<bool>,
    #[allow(dead_code)]
    auth_status: String,
}

struct DiscoveredPiProvider {
    pi_provider_id: String,
    mixin_provider_id: String,
    display_name: String,
    package: Option<String>,
    models: Vec<ProviderModel>,
}

pub fn mixin_provider_id_for(pi_provider_id: &str) -> String {
    let mut slug = String::with_capacity(pi_provider_id.len());
    let mut last_dash = false;
    for ch in pi_provider_id.chars() {
        let lowered = ch.to_ascii_lowercase();
        if lowered.is_ascii_alphanumeric() {
            slug.push(lowered);
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        PI_BRIDGE_PROVIDER_ID.to_owned()
    } else {
        format!("pi-{slug}")
    }
}

pub async fn status() -> anyhow::Result<Status> {
    let root = pi_plugins::root()?;
    let node_version = match pi_plugins::node() {
        Ok(path) => {
            let mut command = Command::new(path);
            platform::prepare_background_tokio_command(&mut command);
            let output = tokio::time::timeout(
                Duration::from_secs(5),
                command.arg("--version").kill_on_drop(true).output(),
            )
            .await??;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        }
        Err(_) => None,
    };
    let runtime_initialized = pi_plugins::pi_cli_path(&root).is_file();
    let pi_version = runtime_initialized
        .then(|| installed_pi_package_version(&root))
        .flatten();
    let registry = pi_plugins::npm_registry()?;
    let (latest_pi_version, mut pi_update_error) = if runtime_initialized {
        match latest_pi_version(&registry).await {
            Ok(version) => (Some(version), None),
            Err(error) => (None, Some(error.to_string())),
        }
    } else {
        (None, None)
    };
    if runtime_initialized
        && pi_version
            .as_deref()
            .is_none_or(|v| semver::Version::parse(v).is_err())
    {
        pi_update_error = Some("cannot read installed Pi version".to_owned());
    }
    let pi_update_available = pi_version
        .as_deref()
        .and_then(|v| semver::Version::parse(v).ok())
        .zip(
            latest_pi_version
                .as_deref()
                .and_then(|v| semver::Version::parse(v).ok()),
        )
        .is_some_and(|(installed, latest)| latest > installed);
    let installed_packages = installed_sources(&root).await?;
    let (
        discovered_providers,
        provider_details,
        discovered_models,
        commands,
        bridge_error,
        extension_errors,
    ) = if runtime_initialized && !installed_packages.is_empty() {
        match bridge_catalog().await {
            Ok((health, catalog)) => {
                let details = health
                    .provider_details
                    .into_iter()
                    .map(|mut detail| {
                        detail.mixin_provider_id = mixin_provider_id_for(&detail.id);
                        if detail.display_name.trim().is_empty() {
                            detail.display_name = detail.id.clone();
                        }
                        detail
                    })
                    .collect();
                (
                    health.providers,
                    details,
                    catalog.data.into_iter().map(|model| model.id).collect(),
                    health.commands,
                    None,
                    catalog.extension_errors,
                )
            }
            Err(error) => (
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Some(error.to_string()),
                0,
            ),
        }
    } else {
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), None, 0)
    };
    Ok(Status {
        node_available: node_version.is_some(),
        node_version,
        runtime_initialized,
        pi_version,
        installed_packages,
        discovered_providers,
        provider_details,
        discovered_models,
        commands,
        bridge_error,
        extension_errors,
        npm_registry: registry,
        npm_registry_choices: pi_plugins::npm_registry_choices()?,
        latest_pi_version,
        pi_update_error,
        pi_update_available,
    })
}

fn installed_pi_package_version(root: &Path) -> Option<String> {
    let text =
        std::fs::read_to_string(pi_plugins::pi_package_path(root).join("package.json")).ok()?;
    let package: serde_json::Value = serde_json::from_str(&text).ok()?;
    package["version"]
        .as_str()
        .map(|version| version.trim().to_owned())
        .filter(|version| semver::Version::parse(version).is_ok())
}

async fn latest_pi_version(registry: &str) -> anyhow::Result<String> {
    let response = market_http()?
        .get(format!("{registry}/{PI_PACKAGE}/latest"))
        .send()
        .await
        .context("check latest Pi version")?
        .error_for_status()?;
    let package: serde_json::Value = response.json().await.context("read latest Pi version")?;
    let version = package["version"]
        .as_str()
        .map(|version| version.trim().to_owned())
        .filter(|version| !version.is_empty())
        .context("registry response has no Pi version")?;
    semver::Version::parse(&version).context("registry returned an invalid Pi version")?;
    Ok(version)
}

async fn bridge_catalog() -> anyhow::Result<(BridgeHealth, BridgeCatalog)> {
    let endpoint = SHARED_BRIDGE.endpoint().await?;
    let health = bridge_http()?
        .get(format!("{}/health", endpoint.base_url))
        .bearer_auth(&endpoint.token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok((health, catalog_at(&endpoint).await?))
}

pub async fn install(spec: &str) -> Result<usize, OperationError> {
    let spec = npm_source(spec).map_err(before_commit)?;
    let root = pi_plugins::root().map_err(before_commit)?;
    let _lock = operation_lock(&root).await.map_err(before_commit)?;
    bootstrap(&root).await.map_err(before_commit)?;
    quiet_pi(
        &root,
        &["install", &spec, "--no-approve"],
        "install Pi package",
    )
    .await
    .map_err(before_commit)?;
    after_change(&root).await
}

pub async fn remove(spec: &str) -> Result<usize, OperationError> {
    let spec = npm_source(spec).map_err(before_commit)?;
    let root = pi_plugins::root().map_err(before_commit)?;
    let _lock = operation_lock(&root).await.map_err(before_commit)?;
    quiet_pi(
        &root,
        &["remove", &spec, "--no-approve"],
        "remove Pi package",
    )
    .await
    .map_err(before_commit)?;
    // Drop the package's providers right away so a failing model sync cannot
    // leave them behind in the gateway configuration.
    if crate::config::stored_config_path().is_file() {
        let package = npm_name(&spec);
        crate::config::mutate_stored_config(|config| {
            // `spec` is always an npm source, so only npm sources can match.
            let owned_by_package = |provider: &crate::provider::ProviderDefinition| {
                is_managed_provider(provider)
                    && provider.pi_plugin_package.as_deref().is_some_and(|source| {
                        source.starts_with("npm:") && npm_name(source) == package
                    })
            };
            if config
                .providers
                .iter()
                .any(|provider| !owned_by_package(provider))
            {
                config
                    .providers
                    .retain(|provider| !owned_by_package(provider));
            } else {
                // The gateway needs at least one provider entry, so retire
                // the package's providers instead of deleting them.
                for provider in &mut config.providers {
                    provider.enabled = false;
                    provider.codex_thread_title_model = None;
                    provider.selected_models.clear();
                    let _ = apply_discovered_models(provider, Vec::new())?;
                }
            }
            super::routing::disable_unavailable_routes(config)?;
            Ok(())
        })
        .map_err(|source| OperationError::AfterCommit {
            stage: "Pi provider cleanup",
            source,
        })?;
    }
    after_change(&root).await
}

pub async fn update(spec: Option<&str>) -> Result<usize, OperationError> {
    let spec = spec.map(npm_source).transpose().map_err(before_commit)?;
    let root = pi_plugins::root().map_err(before_commit)?;
    let _lock = operation_lock(&root).await.map_err(before_commit)?;
    let args = match spec.as_deref() {
        Some(source) => vec!["update", "--extension", source, "--no-approve"],
        None => vec!["update", "--extensions", "--no-approve"],
    };
    quiet_pi(&root, &args, "update Pi packages")
        .await
        .map_err(before_commit)?;
    after_change(&root).await
}

pub async fn upgrade_runtime(if_outdated: bool) -> Result<String, OperationError> {
    let root = pi_plugins::root().map_err(before_commit)?;
    let registry = pi_plugins::npm_registry().map_err(before_commit)?;
    let installed_before_lock = installed_pi_package_version(&root);
    let latest = if installed_before_lock.is_some() {
        Some(latest_pi_version(&registry).await.map_err(before_commit)?)
    } else {
        None
    };
    let _lock = operation_lock(&root).await.map_err(before_commit)?;
    if pi_plugins::npm_registry().map_err(before_commit)? != registry {
        return Err(before_commit(anyhow!(
            "npm registry changed during Pi update; retry"
        )));
    }
    let installed = installed_pi_package_version(&root);
    let repair = !pi_plugins::pi_cli_path(&root).is_file() || installed.is_none();
    if let Some(installed) = installed {
        let latest = latest
            .as_deref()
            .context("Pi runtime changed during update; retry")
            .map_err(before_commit)?;
        let current_version =
            semver::Version::parse(&installed).map_err(|e| before_commit(e.into()))?;
        let latest_version = semver::Version::parse(latest).map_err(|e| before_commit(e.into()))?;
        if latest_version < current_version && repair {
            return Err(before_commit(anyhow!(
                "cannot repair Pi runtime from an older registry version"
            )));
        }
        if latest_version <= current_version && !repair {
            return Ok(installed);
        }
    } else if if_outdated {
        return Err(before_commit(anyhow!("cannot read installed Pi version")));
    }
    bootstrap_pi_package(&root, latest.as_deref().unwrap_or("latest"), repair)
        .await
        .map_err(before_commit)?;
    let version = installed_pi_package_version(&root)
        .context("cannot read installed Pi version")
        .map_err(|source| OperationError::AfterCommit {
            stage: "Pi runtime version",
            source,
        })?;
    if installed_sources(&root)
        .await
        .map_err(|source| OperationError::AfterCommit {
            stage: "Pi package discovery",
            source,
        })?
        .is_empty()
    {
        pi_plugins::invalidate(&root)
            .await
            .map_err(|source| OperationError::AfterCommit {
                stage: "Pi runtime invalidation",
                source,
            })?;
    } else {
        after_change(&root).await?;
    }
    Ok(version)
}

pub async fn set_npm_registry(value: &str) -> Result<String, OperationError> {
    let root = pi_plugins::root().map_err(before_commit)?;
    let _lock = operation_lock(&root).await.map_err(before_commit)?;
    let registry = pi_plugins::set_npm_registry(value).map_err(before_commit)?;
    if pi_plugins::pi_cli_path(&root).is_file() {
        pi_plugins::invalidate(&root)
            .await
            .map_err(|source| OperationError::AfterCommit {
                stage: "Pi runtime invalidation",
                source,
            })?;
    }
    Ok(registry)
}

pub async fn auth_login(provider: &str, no_browser: bool) -> Result<usize, OperationError> {
    let root = pi_plugins::root().map_err(before_commit)?;
    let _lock = operation_lock(&root).await.map_err(before_commit)?;
    require_registered_provider(provider)
        .await
        .map_err(before_commit)?;
    let mut command = pi_command(&root).map_err(before_commit)?;
    command.args(["auth", "login", provider]);
    if no_browser {
        command.arg("--no-browser");
    }
    platform::interactive_output_to_stderr(&mut command)
        .context("route isolated Pi sign-in prompts to stderr")
        .map_err(before_commit)?;
    command.kill_on_drop(true);
    let status = tokio::time::timeout(INTERACTION_TIMEOUT, command.status())
        .await
        .context("isolated Pi sign-in timed out")
        .map_err(before_commit)?
        .context("run isolated Pi sign-in")
        .map_err(before_commit)?;
    if !status.success() {
        return Err(before_commit(anyhow!(
            "isolated Pi sign-in exited with {status}"
        )));
    }
    after_change(&root).await
}

pub async fn auth_login_interactive(
    provider: &str,
    interaction: Interaction<'_>,
) -> Result<usize, OperationError> {
    let root = pi_plugins::root().map_err(before_commit)?;
    let _lock = operation_lock(&root).await.map_err(before_commit)?;
    require_registered_provider(provider)
        .await
        .map_err(before_commit)?;
    let result = bridge_interaction(
        "/admin/auth/login",
        json!({ "provider": provider }),
        interaction,
    )
    .await
    .map_err(before_commit)?;
    finish_interaction(&root, &result).await
}

pub async fn auth_logout(provider: &str) -> Result<usize, OperationError> {
    let root = pi_plugins::root().map_err(before_commit)?;
    let _lock = operation_lock(&root).await.map_err(before_commit)?;
    require_registered_provider(provider)
        .await
        .map_err(before_commit)?;
    quiet_pi(
        &root,
        &["auth", "logout", provider],
        "sign out of isolated Pi account",
    )
    .await
    .map_err(before_commit)?;
    after_change(&root).await
}

async fn require_registered_provider(provider: &str) -> anyhow::Result<()> {
    ensure!(
        !provider.is_empty()
            && !provider.starts_with('-')
            && provider.len() <= 256
            && provider
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)),
        "invalid Pi provider identifier"
    );
    let state = bridge_catalog().await?.0;
    ensure!(
        state.providers.iter().any(|id| id == provider),
        "Pi plugin provider {provider} is not loaded"
    );
    Ok(())
}

pub async fn list_commands() -> anyhow::Result<Vec<PluginCommand>> {
    if installed_sources(&pi_plugins::root()?).await?.is_empty() {
        return Ok(Vec::new());
    }
    let endpoint = SHARED_BRIDGE.endpoint().await?;
    Ok(bridge_http()?
        .get(format!("{}/admin/commands", endpoint.base_url))
        .bearer_auth(endpoint.token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

pub async fn info(spec: &str) -> anyhow::Result<PluginInfo> {
    const README_LIMIT: u64 = 64 * 1024;
    let source = npm_source(spec)?;
    let name = npm_name(&source);
    let root = pi_plugins::root()?;
    ensure!(
        installed_sources(&root)
            .await?
            .iter()
            .any(|source| npm_name(source) == name),
        "Pi package {name} is not installed"
    );
    let directory = root.join("agent/npm/node_modules").join(name);
    let mut manifest = Vec::new();
    tokio::fs::File::open(directory.join("package.json"))
        .await
        .with_context(|| format!("open installed Pi package {name}"))?
        .take(MAX_INTERACTION_LINE as u64 + 1)
        .read_to_end(&mut manifest)
        .await?;
    ensure!(
        manifest.len() <= MAX_INTERACTION_LINE,
        "Pi package manifest exceeds size limit"
    );
    let mut info: PluginInfo =
        serde_json::from_slice(&manifest).context("read Pi package manifest")?;
    ensure!(
        info.name == name,
        "Pi package manifest does not match {name}"
    );

    let mut entries = tokio::fs::read_dir(&directory).await?;
    let mut readme = None;
    while let Some(entry) = entries.next_entry().await? {
        let filename = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let rank = match filename.as_str() {
            "readme.md" => 0,
            "readme.markdown" => 1,
            "readme" => 2,
            "readme.txt" => 3,
            _ => continue,
        };
        let candidate = (rank, entry.path());
        if readme.as_ref().is_none_or(|current| &candidate < current)
            && entry.file_type().await?.is_file()
        {
            readme = Some(candidate);
        }
    }
    if let Some((_, path)) = readme {
        let mut text = Vec::new();
        tokio::fs::File::open(path)
            .await?
            .take(README_LIMIT)
            .read_to_end(&mut text)
            .await?;
        info.readme = Some(String::from_utf8_lossy(&text).into_owned());
    }
    Ok(info)
}

pub async fn run_command(name: &str, args: &str) -> anyhow::Result<serde_json::Value> {
    let root = pi_plugins::root()?;
    let _lock = operation_lock(&root).await?;
    let endpoint = SHARED_BRIDGE.endpoint().await?;
    let response = bridge_http()?
        .post(format!("{}/admin/commands/run", endpoint.base_url))
        .bearer_auth(endpoint.token)
        .json(&serde_json::json!({"name": name, "args": args}))
        .send()
        .await?;
    let result = checked_bridge_response(response).await?.json().await?;
    pi_plugins::invalidate(&root).await?;
    let _ = sync_models(&root).await;
    Ok(result)
}

pub async fn run_command_interactive(
    name: &str,
    args: &str,
    interaction: Interaction<'_>,
) -> Result<Value, OperationError> {
    let root = pi_plugins::root().map_err(before_commit)?;
    let _lock = operation_lock(&root).await.map_err(before_commit)?;
    let result = bridge_interaction(
        "/admin/commands/run",
        json!({ "name": name, "args": args }),
        interaction,
    )
    .await
    .map_err(before_commit)?;
    finish_interaction(&root, &result).await?;
    Ok(result)
}

async fn finish_interaction(root: &Path, result: &Value) -> Result<usize, OperationError> {
    if result["committed"].as_bool() != Some(true) {
        return after_change(root).await;
    }
    pi_plugins::invalidate(root)
        .await
        .map_err(|source| OperationError::AfterCommit {
            stage: "Pi runtime invalidation",
            source,
        })?;
    Err(OperationError::AfterCommit {
        stage: "Pi credential synchronization",
        source: anyhow!("Pi stored the credentials but could not refresh the provider"),
    })
}

async fn checked_bridge_response(response: reqwest::Response) -> anyhow::Result<reqwest::Response> {
    if let Err(error) = response.error_for_status_ref() {
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        if let Some(message) = body["error"]["message"].as_str() {
            return Err(anyhow!("{message}"));
        }
        return Err(error.into());
    }
    Ok(response)
}

async fn bridge_interaction(
    path: &str,
    mut request: Value,
    mut interaction: Interaction<'_>,
) -> anyhow::Result<Value> {
    let endpoint = SHARED_BRIDGE.endpoint().await?;
    let http = bridge_http()?;
    let session = uuid::Uuid::new_v4().to_string();
    request["session"] = json!(session);
    let mut response = checked_bridge_response(
        http.post(format!("{}{path}", endpoint.base_url))
            .bearer_auth(&endpoint.token)
            .timeout(INTERACTION_TIMEOUT)
            .json(&request)
            .send()
            .await?,
    )
    .await?;
    let mut line = Vec::new();
    let mut prompts = HashSet::new();
    let mut input_open = true;
    loop {
        tokio::select! {
            reply = interaction.replies.recv(), if input_open => {
                input_open = reply.is_some();
                if let Some(reply) = reply {
                    let mut reply = reply?;
                    let id = reply["id"].as_str().context("Pi reply requires a prompt ID")?;
                    if !prompts.remove(id) {
                        continue;
                    }
                    ensure!(
                        reply["cancel"].as_bool() == Some(true) || reply["value"].is_string(),
                        "Pi reply requires a value or cancellation",
                    );
                    reply["session"] = json!(session);
                    checked_bridge_response(
                        http.post(format!("{}/admin/interaction/answer", endpoint.base_url))
                            .bearer_auth(&endpoint.token)
                            .json(&reply)
                            .send()
                            .await?,
                    )
                    .await?;
                } else {
                    ensure!(prompts.is_empty(), "Pi interaction input closed during a prompt");
                }
            }
            chunk = response.chunk() => {
                let chunk = chunk?.context("Pi bridge closed the interaction before reporting a result")?;
                for part in chunk.split_inclusive(|byte| *byte == b'\n') {
                    ensure!(line.len() + part.len() <= MAX_INTERACTION_LINE, "Pi interaction event exceeds size limit");
                    line.extend_from_slice(part);
                    if !part.ends_with(b"\n") {
                        continue;
                    }
                    let event = serde_json::from_slice::<Value>(&line).context("decode Pi interaction event")?;
                    line.clear();
                    match event["type"].as_str() {
                        Some("result") => return Ok(event),
                        Some("error") if event["committed"].as_bool() == Some(true) => return Ok(event),
                        Some("error") => return Err(anyhow!("{}", event["message"].as_str().unwrap_or("Pi interaction failed"))),
                        Some("prompt") => {
                            ensure!(input_open, "Pi interaction input closed during a prompt");
                            let id = event["id"].as_str().context("Pi bridge prompt did not include an ID")?;
                            prompts.insert(id.to_owned());
                        }
                        Some("prompt_cancelled") => {
                            if let Some(id) = event["id"].as_str() {
                                prompts.remove(id);
                            }
                        }
                        _ => {}
                    }
                    (interaction.on_event)(event)?;
                }
            }
        }
    }
}

pub async fn sync() -> anyhow::Result<usize> {
    Ok(sync_with_changes().await?.0)
}

pub(crate) async fn sync_with_changes() -> anyhow::Result<(usize, ModelDiscoveryChanges)> {
    let root = pi_plugins::root()?;
    let _lock = operation_lock(&root).await?;
    sync_models(&root).await
}

async fn after_change(root: &Path) -> Result<usize, OperationError> {
    pi_plugins::invalidate(root)
        .await
        .map_err(|source| OperationError::AfterCommit {
            stage: "Pi runtime invalidation",
            source,
        })?;
    let count = sync_models(root)
        .await
        .map(|(count, _)| count)
        .map_err(|source| OperationError::AfterCommit {
            stage: "Pi model synchronization",
            source,
        })?;
    Ok(count)
}

fn before_commit(source: anyhow::Error) -> OperationError {
    OperationError::BeforeCommit { source }
}

async fn sync_models(root: &Path) -> anyhow::Result<(usize, ModelDiscoveryChanges)> {
    let providers = discover_provider_models(root).await?;
    let count = providers.iter().map(|provider| provider.models.len()).sum();
    let changes = tokio::task::spawn_blocking(move || save_provider_models(providers)).await??;
    Ok((count, changes))
}

pub(crate) async fn configured_models(
    pi_provider_id: Option<&str>,
) -> anyhow::Result<Vec<ProviderModel>> {
    let providers = discover_provider_models(&pi_plugins::root()?).await?;
    Ok(providers
        .into_iter()
        .filter(|provider| pi_provider_id.is_none_or(|id| provider.pi_provider_id == id))
        .flat_map(|provider| provider.models)
        .collect())
}

async fn discover_provider_models(root: &Path) -> anyhow::Result<Vec<DiscoveredPiProvider>> {
    if installed_sources(root).await?.is_empty() {
        return Ok(Vec::new());
    }
    let endpoint = SHARED_BRIDGE.endpoint().await?;
    bridge_http()?
        .post(format!("{}/admin/models/refresh", endpoint.base_url))
        .bearer_auth(&endpoint.token)
        .send()
        .await?
        .error_for_status()?;
    let catalog = catalog_at(&endpoint).await?;
    let mut grouped: BTreeMap<String, DiscoveredPiProvider> = BTreeMap::new();
    for model in catalog.data {
        let pi_provider_id = model.provider.clone();
        let display_name = model
            .provider_display_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| pi_provider_id.clone());
        let package = model.package.clone();
        let entry = grouped
            .entry(pi_provider_id.clone())
            .or_insert_with(|| DiscoveredPiProvider {
                mixin_provider_id: mixin_provider_id_for(&pi_provider_id),
                pi_provider_id,
                display_name,
                package,
                models: Vec::new(),
            });
        if entry.package.is_none() {
            entry.package = model.package.clone();
        }
        entry.models.push(ProviderModel::from(model));
    }
    Ok(grouped.into_values().collect())
}

impl From<PiModel> for ProviderModel {
    fn from(model: PiModel) -> Self {
        Self {
            id: model.id,
            display_name: Some(model.name),
            context_window: model.context_window,
            max_output_tokens: model.max_tokens,
            supports_thinking: model.reasoning,
            supports_image: model.supports_image,
            ..Self::default()
        }
    }
}

fn save_provider_models(
    providers: Vec<DiscoveredPiProvider>,
) -> anyhow::Result<ModelDiscoveryChanges> {
    if providers.is_empty() && !crate::config::stored_config_path().is_file() {
        return Ok(ModelDiscoveryChanges::default());
    }
    crate::config::mutate_stored_config(|config| {
        let mut total = ModelDiscoveryChanges::default();
        let active_ids: HashSet<String> = providers
            .iter()
            .map(|provider| provider.mixin_provider_id.clone())
            .collect();

        for discovered in providers {
            let existing = config.providers.iter().position(|provider| {
                provider.id == discovered.mixin_provider_id
                    || (is_managed_provider(provider)
                        && provider.pi_provider_id.as_deref()
                            == Some(discovered.pi_provider_id.as_str()))
            });
            if let Some(index) = existing {
                ensure!(
                    is_managed_provider(&config.providers[index]),
                    "provider ID {} is already in use",
                    discovered.mixin_provider_id
                );
                let provider = &mut config.providers[index];
                provider.display_name = discovered.display_name;
                provider.pi_provider_id = Some(discovered.pi_provider_id);
                provider.pi_plugin_package = discovered.package;
                if provider.cached_models.is_empty() {
                    provider.enabled = true;
                    provider.models_refreshed_at_ms = None;
                }
                if provider
                    .codex_thread_title_model
                    .as_ref()
                    .is_some_and(|id| {
                        !discovered.models.iter().any(|model| &model.id == id)
                            && !provider
                                .cached_models
                                .iter()
                                .any(|model| &model.id == id && model.manually_added)
                    })
                {
                    provider.codex_thread_title_model = None;
                }
                let changes = apply_discovered_models(provider, discovered.models)?;
                total.added.extend(changes.added);
                total.removed.extend(changes.removed);
                total.auto_selected.extend(changes.auto_selected);
            } else {
                let mut provider = ProviderPreset::Custom.create(&discovered.mixin_provider_id, "");
                provider.display_name = discovered.display_name;
                provider.base_url = PI_BRIDGE_PLACEHOLDER_URL.to_owned();
                provider.api_path = "/v1/chat/completions".to_owned();
                provider.protocol = ProviderProtocol::OpenAiChat;
                provider.model_source = ProviderModelSource::Static;
                provider.pi_provider_id = Some(discovered.pi_provider_id);
                provider.pi_plugin_package = discovered.package;
                let mut changes = apply_discovered_models(&mut provider, discovered.models)?;
                changes.added = provider
                    .cached_models
                    .iter()
                    .map(|model| model.id.clone())
                    .collect();
                changes.auto_selected = provider.selected_models.clone();
                total.added.extend(changes.added);
                total.removed.extend(changes.removed);
                total.auto_selected.extend(changes.auto_selected);
                config.providers.push(provider);
            }
        }

        let stale_indices: Vec<usize> = config
            .providers
            .iter()
            .enumerate()
            .filter(|(_, provider)| {
                is_managed_provider(provider) && !active_ids.contains(&provider.id)
            })
            .map(|(index, _)| index)
            .collect();
        for index in stale_indices.into_iter().rev() {
            if config.providers.len() > 1 {
                let removed_provider = config.providers.remove(index);
                total.removed.extend(
                    removed_provider
                        .cached_models
                        .into_iter()
                        .map(|model| model.id),
                );
            } else {
                let provider = &mut config.providers[index];
                total.removed.extend(
                    std::mem::take(&mut provider.cached_models)
                        .into_iter()
                        .map(|model| model.id),
                );
                provider.enabled = false;
                provider.codex_thread_title_model = None;
                let _ = apply_discovered_models(provider, Vec::new())?;
            }
        }

        super::routing::disable_unavailable_routes(config)?;
        Ok(total)
    })
}

async fn catalog_at(endpoint: &pi_plugins::BridgeEndpoint) -> anyhow::Result<BridgeCatalog> {
    Ok(bridge_http()?
        .get(format!("{}/v1/models", endpoint.base_url))
        .bearer_auth(&endpoint.token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

fn bridge_http() -> anyhow::Result<&'static reqwest::Client> {
    static HTTP: LazyLock<Result<reqwest::Client, reqwest::Error>> = LazyLock::new(|| {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .build()
    });
    HTTP.as_ref()
        .map_err(|error| anyhow!("create Pi bridge HTTP client: {error}"))
}

fn market_http() -> anyhow::Result<&'static reqwest::Client> {
    static HTTP: LazyLock<Result<reqwest::Client, reqwest::Error>> = LazyLock::new(|| {
        crate::platform::proxy::auto_proxy(reqwest::Client::builder())
            .timeout(Duration::from_secs(5))
            .build()
    });
    HTTP.as_ref()
        .map_err(|error| anyhow!("create npm registry client: {error}"))
}

async fn installed_sources(root: &Path) -> anyhow::Result<Vec<String>> {
    let settings = match tokio::fs::read(root.join("agent/settings.json")).await {
        Ok(bytes) => serde_json::from_slice::<Settings>(&bytes)
            .context("read isolated Pi package settings")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("read isolated Pi package settings"),
    };
    Ok(settings
        .packages
        .into_iter()
        .map(|package| match package {
            PackageSource::Direct(source) | PackageSource::Filtered { source } => source,
        })
        .collect())
}

fn npm_source(spec: &str) -> anyhow::Result<String> {
    let spec = spec.strip_prefix("npm:").unwrap_or(spec);
    let name = npm_name(spec);
    let version = spec
        .get(name.len()..)
        .and_then(|value| value.strip_prefix('@'));
    ensure!(
        valid_npm_name(name)
            && version.is_none_or(|value| {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b".-_+^~".contains(&byte))
            })
            && spec.len() <= 256,
        "expected an npm package name, optionally followed by @version"
    );
    Ok(format!("npm:{spec}"))
}

fn npm_name(spec: &str) -> &str {
    let text = spec.strip_prefix("npm:").unwrap_or(spec);
    text.get(1..)
        .and_then(|suffix| suffix.find('@'))
        .map_or(text, |index| &text[..index + 1])
}

fn valid_npm_name(name: &str) -> bool {
    let valid_part = |part: &str| {
        part.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte))
    };
    if let Some(scoped) = name.strip_prefix('@') {
        scoped
            .split_once('/')
            .is_some_and(|(scope, package)| valid_part(scope) && valid_part(package))
    } else {
        valid_part(name)
    }
}

async fn operation_lock(root: &Path) -> anyhow::Result<File> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        for path in [&root, &root.join("agent"), &root.join("workspace")] {
            platform::ensure_owner_only_dir(path)?;
        }
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("operation.lock"))?;
        platform::set_owner_only_mode_on(&file)?;
        platform::lock_exclusive(&file)?;
        Ok(file)
    })
    .await?
}

async fn bootstrap(root: &Path) -> anyhow::Result<()> {
    if pi_plugins::pi_cli_path(root).is_file() {
        return Ok(());
    }
    bootstrap_pi_package(root, "latest", false).await
}

async fn bootstrap_pi_package(root: &Path, version: &str, repair: bool) -> anyhow::Result<()> {
    let npm = agent_cli::find_command("npm").context("Pi plugins require npm")?;
    let mut command = Command::new(npm);
    pi_plugins::configure_pi_command(&mut command, root)?;
    platform::prepare_background_tokio_command(&mut command);
    let spec = format!("{PI_PACKAGE}@{version}");
    command
        .args(["install", "--no-audit", "--no-fund", "--prefix"])
        .arg(root)
        .arg(spec);
    if repair {
        command.arg("--force");
    }
    quiet_command(command, "install isolated Pi runtime").await?;
    ensure!(
        pi_plugins::pi_cli_path(root).is_file(),
        "npm did not install the Pi runtime CLI"
    );
    Ok(())
}

fn pi_command(root: &Path) -> anyhow::Result<Command> {
    let cli = pi_plugins::pi_cli_path(root);
    ensure!(cli.is_file(), "Pi plugin runtime is not initialized");
    let mut command = Command::new(pi_plugins::node()?);
    pi_plugins::configure_pi_command(&mut command, root)?;
    command.arg(cli);
    Ok(command)
}

async fn quiet_pi(root: &Path, args: &[&str], action: &str) -> anyhow::Result<()> {
    let mut command = pi_command(root)?;
    platform::prepare_background_tokio_command(&mut command);
    command.args(args);
    quiet_command(command, action).await
}

async fn quiet_command(mut command: Command, action: &str) -> anyhow::Result<()> {
    platform::isolate_tokio_process_group(&mut command);
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| action.to_owned())?;
    let status = match tokio::time::timeout(Duration::from_secs(240), child.wait()).await {
        Ok(status) => status.with_context(|| action.to_owned())?,
        Err(_) => {
            platform::terminate_isolated_tokio_child(child.id(), &mut child).await;
            anyhow::bail!("{action} timed out");
        }
    };
    ensure!(status.success(), "{action} exited with {status}");
    Ok(())
}
