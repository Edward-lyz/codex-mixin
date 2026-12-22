//! Source-verified magpie configuration schemas. Protocol and app API
//! restrictions are explicit capabilities, never successful placeholder writes.
use std::path::{Path, PathBuf};

use crate::clients::IntegrationStatus;
use anyhow::Context;
use serde_json::{Value, json};

mod alma;
mod aside;
mod cindy;
mod crommacode;
mod dotenv;
mod engine;
mod hanako;
mod native_http;
pub mod plugin_agent;
mod registry;
mod schemas;
mod startup;
mod zed;

pub use registry::spec;

const PROVIDER: &str = "codex-mixin";
const FREEHAND_HOME_ENV: &str = "FREEHAND_HOME";
const AGY_CUSTOM_MODELS: &str = "/customModelsConfig/customModels";
const AGY_MODEL_PREFIX: &str = "codex-mixin/";
const AGY_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const FREEHAND_API_KEY_ENV: &str = "CODEX_MIXIN_FREEHAND_API_KEY";
const DETAIL: &str = "Disconnect restores the saved managed fields and preserves unrelated settings. Restart the agent after changing its configuration. Edited managed fields require manual reconciliation before disconnect.";

pub struct FrameworkModel {
    pub id: String,
    pub name: String,
    /// Optional provider rate, rendered through native client metadata when supported.
    pub ratio: Option<String>,
    pub context_window: u64,
    pub max_tokens: u64,
    pub supports_image: bool,
    pub protocol: crate::provider::ProviderProtocol,
    pub efforts: Vec<String>,
    /// Preferred level from the resolved capabilities; adapters fall back to
    /// their first advertised menu entry when this level is not offered.
    pub default_effort: Option<String>,
}

pub fn name(id: &str) -> anyhow::Result<&'static str> {
    Ok(registry::spec(id)?.name)
}

pub fn is_native_models(id: &str) -> bool {
    registry::spec(id).is_ok_and(registry::FrameworkSpec::is_native_models)
}

pub fn revoke_key_before_remove(id: &str) -> bool {
    registry::spec(id).is_ok_and(|spec| spec.revoke_key_before_remove)
}

pub fn limitation(id: &str) -> Option<&'static str> {
    (id == "cursor-local" && crate::platform::agent_cli::cursor_editor_program().is_err())
        .then_some("Install Grok Build Private Inference to connect this desktop client.")
}

pub fn require_supported(id: &str) -> anyhow::Result<()> {
    name(id)?;
    if let Some(reason) = limitation(id) {
        anyhow::bail!("{id}: {reason}");
    }
    Ok(())
}

pub fn manifest_path(id: &str, state: &Path) -> anyhow::Result<PathBuf> {
    name(id)?;
    Ok(state
        .join("framework-integrations")
        .join(format!("{id}.json")))
}

pub fn status(id: &str, manifest: &Path) -> anyhow::Result<IntegrationStatus> {
    let spec = registry::spec(id)?;
    if let Some(driver) = spec.native_app_driver() {
        return Ok(
            (driver.status)(manifest).unwrap_or_else(|error| IntegrationStatus {
                state: "error",
                mode: Some("native_app"),
                detail: "Native integration could not be inspected.",
                error: Some(format!("{error:#}")),
            }),
        );
    }
    let native = spec.is_native_models();
    if let Some(detail) = limitation(id) {
        return Ok(IntegrationStatus {
            state: if manifest.exists() {
                "drift"
            } else {
                "unsupported"
            },
            mode: None,
            detail,
            error: None,
        });
    }
    let launch_required = spec.requires_launch();
    let managed = engine::is_managed_except(manifest, spec.free_fields).and_then(|managed| {
        if managed && launch_required {
            let journal = engine::read_record(manifest)?.context("missing integration journal")?;
            anyhow::ensure!(
                journal["entries"].as_array().is_some_and(|entries| entries
                    .iter()
                    .any(|entry| entry["path"] == json!(manifest.with_extension("launch.json")))),
                "managed launch environment is missing; disconnect and reconnect this agent"
            );
        }
        let startup_ready = !managed || !launch_required || startup::is_installed(manifest)?;
        Ok((managed, startup_ready))
    });
    Ok(match managed {
        Ok((managed, startup_ready)) => IntegrationStatus {
            state: if managed && !startup_ready {
                "pending"
            } else if managed {
                "managed"
            } else {
                "unmanaged"
            },
            mode: native.then_some("native_models"),
            detail: if managed && !startup_ready {
                "Reconnect to install terminal startup entries, then open a new terminal. The explicit agent run command remains available."
            } else if native {
                "Native vendor model management; this agent does not expose a custom gateway endpoint."
            } else {
                DETAIL
            },
            error: None,
        },
        Err(error) => IntegrationStatus {
            state: if manifest.exists() { "drift" } else { "error" },
            mode: native.then_some("native_models"),
            detail: DETAIL,
            error: Some(format!("{error:#}")),
        },
    })
}

pub fn install(
    id: &str,
    manifest: &Path,
    base: &str,
    key: &str,
    models: &[FrameworkModel],
) -> anyhow::Result<()> {
    require_supported(id)?;
    let spec = registry::spec(id)?;
    if let Some(driver) = spec.native_app_driver() {
        return (driver.install)(manifest, base, key, models);
    }
    if spec.is_native_models() {
        let selected = native_model(id, manifest, None, None)?;
        if selected["managed"] == true {
            return Ok(());
        }
        let model = selected["model"]
            .as_str()
            .filter(|model| !model.is_empty())
            .context("select a vendor-native model with agent model --model before connecting")?;
        native_model(
            id,
            manifest,
            Some(model),
            selected["effort"].as_str().filter(|_| id == "copilot"),
        )?;
        return Ok(());
    }
    if manifest.exists() {
        anyhow::ensure!(
            matches!(status(id, manifest)?.state, "managed" | "pending"),
            "integration requires attention; disconnect and reconnect this agent"
        );
        if startup::required(id) {
            startup::install(id, manifest)?;
        }
        return Ok(());
    }
    anyhow::ensure!(
        !models.is_empty(),
        "no selected models are available for {id}"
    );
    let patches = schemas::patches(id, base, key, models)?;
    let mut patches = patches;
    let environment = match id {
        "agy" => Some(json!({"GOOGLE_GEMINI_BASE_URL":base,"GEMINI_API_KEY":key})),
        "cursor-local" => Some(
            json!({"CURSOR_LOCAL_AGENT_BASE_URL":format!("{base}/v1"),"CURSOR_LOCAL_AGENT_API_KEY":key}),
        ),
        "muse" => Some(json!({"META_API_KEY":key})),
        "freehand" => Some(json!({
            FREEHAND_API_KEY_ENV: key,
            FREEHAND_HOME_ENV: schemas::freehand_home()?,
        })),
        "commandcode" => Some(if cfg!(feature = "client-auth") {
            json!({"CMD_LOCAL_ONLY":"1","CODEX_MIXIN_COMMANDCODE_API_KEY":key})
        } else {
            json!({"CMD_LOCAL_ONLY":"1"})
        }),
        "fx" | "empryo" | "ante" if cfg!(feature = "client-auth") => {
            Some(json!({format!("CODEX_MIXIN_{}_API_KEY",id.to_uppercase()):key}))
        }
        _ => None,
    };
    if let Some(environment) = environment {
        patches.push(engine::Patch {
            path: manifest.with_extension("launch.json"), format: engine::Format::Json,
            fields: vec![(vec![],json!({"environment":environment,"model":if id=="agy" {format!("{PROVIDER}/{}",models[0].id)} else {models[0].id.clone()}}))],
            remove_fields: Vec::new(),
        });
    }
    engine::apply(manifest, patches)?;
    let startup_result = if startup::required(id) {
        startup::install(id, manifest)
    } else {
        Ok(())
    };
    if let Err(error) = startup_result {
        startup::remove(manifest)
            .context("recover terminal startup entries after failed install")?;
        engine::remove(manifest)
            .context("recover agent configuration after failed startup install")?;
        return Err(error);
    }
    Ok(())
}

/// Only managed launchers read this private record; callers never print it.
pub fn launch_environment(
    id: &str,
    manifest: &Path,
) -> anyhow::Result<(std::collections::BTreeMap<String, String>, Option<String>)> {
    name(id)?;
    let state = status(id, manifest)?.state;
    anyhow::ensure!(
        state == "managed" || (state == "pending" && startup::required(id)),
        "connect {id} before starting a managed session"
    );
    let path = manifest.with_extension("launch.json");
    if !path.exists() {
        return Ok((std::collections::BTreeMap::new(), None));
    }
    let record = engine::read_config(&path, engine::Format::Json)?;
    let environment = record["environment"]
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("invalid managed launch environment"))?;
    let environment = environment
        .iter()
        .map(|(name, value)| {
            anyhow::ensure!(
                name.starts_with("CODEX_MIXIN_")
                    || [
                        "GOOGLE_GEMINI_BASE_URL",
                        "GEMINI_API_KEY",
                        "CURSOR_LOCAL_AGENT_BASE_URL",
                        "CURSOR_LOCAL_AGENT_API_KEY",
                        "META_API_KEY",
                        FREEHAND_HOME_ENV,
                        "CMD_LOCAL_ONLY"
                    ]
                    .contains(&name.as_str()),
                "unexpected managed launch variable"
            );
            let value = value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("invalid managed launch value"))?;
            anyhow::ensure!(
                !value.chars().any(char::is_control),
                "invalid managed launch value"
            );
            Ok((name.clone(), value.to_owned()))
        })
        .collect::<anyhow::Result<std::collections::BTreeMap<_, _>>>()?;
    let mut model = record
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(settings_path) = registry::spec(id)?.managed_model_settings {
        let settings = engine::read_config(&home_path("", settings_path)?, engine::Format::Json)?;
        if let Some(alias) = settings["model"].as_str()
            && let Some(upstream) = alias.strip_prefix(AGY_MODEL_PREFIX)
            && let Some(entry) = settings
                .pointer(AGY_CUSTOM_MODELS)
                .and_then(|models| models.get(alias))
            && entry["apiProvider"] == "gemini"
            && entry["modelName"] == upstream
        {
            model = Some(alias.to_owned());
        }
    }
    Ok((environment, model))
}

/// Read or change a model in an agent's own configuration.
pub fn native_model(
    id: &str,
    manifest: &Path,
    model: Option<&str>,
    effort: Option<&str>,
) -> anyhow::Result<Value> {
    let spec = registry::spec(id)?;
    if let Some(settings_path) = spec.managed_model_settings {
        let (_, current) = launch_environment(id, manifest)?;
        let path = home_path("", settings_path)?;
        let mut settings = engine::read_config(&path, engine::Format::Json)?;
        let alias = match model {
            Some(model) if model.starts_with(AGY_MODEL_PREFIX) => model.to_owned(),
            Some(model) => format!("{AGY_MODEL_PREFIX}{model}"),
            None => current.context("managed AGY model is missing")?,
        };
        let upstream = alias
            .strip_prefix(AGY_MODEL_PREFIX)
            .filter(|model| !model.trim().is_empty() && !model.chars().any(char::is_control))
            .context("invalid AGY model ID")?;
        let entry = settings
            .pointer_mut(AGY_CUSTOM_MODELS)
            .and_then(|models| models.get_mut(&alias))
            .filter(|entry| entry["apiProvider"] == "gemini" && entry["modelName"] == upstream)
            .with_context(|| format!("model {alias} is not in the connected AGY model list"))?;
        if let Some(effort) = effort {
            anyhow::ensure!(
                AGY_EFFORTS.contains(&effort),
                "unsupported AGY reasoning effort; use low, medium, high, xhigh or max"
            );
            entry["thinkingLevel"] = json!(effort);
        }
        let selected_effort = entry.get("thinkingLevel").cloned();
        if model.is_some() || effort.is_some() {
            settings["model"] = json!(alias);
            crate::platform::write_owner_only(&path, &serde_json::to_vec_pretty(&settings)?)?;
        }
        return Ok(json!({
            "id":id,"capability":"gateway","model":alias,"effort":selected_effort,"managed":true
        }));
    }
    anyhow::ensure!(spec.is_native_models(), "{id} does not support agent model");
    let path = match id {
        "copilot" => home_path("", ".copilot/settings.json")?,
        "devin" => crate::platform::agent_cli::devin_settings_path()?,
        _ => anyhow::bail!("native model management requires copilot or devin"),
    };
    native_model_at(id, manifest, &path, model, effort)
}

fn native_model_at(
    id: &str,
    manifest: &Path,
    path: &Path,
    model: Option<&str>,
    effort: Option<&str>,
) -> anyhow::Result<Value> {
    use engine::{Format, Patch};
    anyhow::ensure!(
        matches!(id, "copilot" | "devin"),
        "unsupported native model manager"
    );
    anyhow::ensure!(
        model.is_some() || effort.is_none(),
        "--effort requires --model"
    );
    if let Some(model) = model {
        anyhow::ensure!(
            !model.trim().is_empty() && model.len() <= 256 && !model.chars().any(char::is_control),
            "invalid native model id"
        );
        anyhow::ensure!(
            id == "copilot" || effort.is_none(),
            "--effort applies only to Copilot; use a native model variant for Devin"
        );
        if let Some(effort) = effort {
            anyhow::ensure!(
                ["low", "medium", "high", "xhigh"].contains(&effort),
                "unsupported native reasoning effort"
            );
        }
        let fields = match id {
            "copilot" => {
                let mut fields = vec![field(&["model"], json!(model))];
                if let Some(effort) = effort {
                    fields.push(field(&["effortLevel"], json!(effort)));
                }
                fields
            }
            _ => vec![field(&["agent", "model"], json!(model))],
        };
        // The existing journal checks ownership before restoring. Reapply only
        // these native fields, retaining all unrelated changes and credentials.
        engine::remove(manifest)?;
        engine::apply(
            manifest,
            vec![Patch {
                path: path.to_owned(),
                format: Format::Json,
                fields,
                remove_fields: Vec::new(),
            }],
        )?;
    }
    let value = engine::read_config(path, Format::Json)?;
    let selected = match id {
        "copilot" => value.get("model"),
        _ => value.pointer("/agent/model"),
    }
    .cloned()
    .unwrap_or(Value::Null);
    Ok(
        json!({"id":id,"capability":"native_models","model":selected,"effort":value.get("effortLevel"),"managed":engine::is_managed(manifest)?}),
    )
}

/// Explicit one-way cleanup for the removed native Cursor adapter.
pub fn remove_retired_cursor(state: &Path) -> anyhow::Result<()> {
    let manifest = state.join("framework-integrations/cursor.json");
    let Some(journal) = engine::read_record(&manifest)? else {
        return Ok(());
    };
    let expected = home_path("", ".cursor/cli-config.json")?;
    anyhow::ensure!(
        journal["entries"].as_array().is_some_and(|entries| {
            entries.len() == 1
                && entries[0]["path"] == json!(expected)
                && entries[0]["format"] == "Json"
                && entries[0]["fields"].as_array().is_some_and(|fields| {
                    fields.len() == 2
                        && fields.iter().any(|field| field["path"] == json!(["model"]))
                        && fields
                            .iter()
                            .any(|field| field["path"] == json!(["hasChangedDefaultModel"]))
                })
        }),
        "unexpected retired Cursor undo journal; no settings were changed"
    );
    engine::remove(&manifest)
}

pub fn remove(id: &str, manifest: &Path) -> anyhow::Result<()> {
    let spec = registry::spec(id)?;
    if let Some(driver) = spec.native_app_driver() {
        return (driver.remove)(manifest);
    }
    // Report a managed-field conflict before startup entries are removed,
    // so a refused disconnect leaves the integration fully connected.
    engine::verify_removable(manifest, spec.free_fields)?;
    startup::remove(manifest)?;
    engine::remove_except(manifest, spec.free_fields)
}

fn field(keys: &[&str], value: Value) -> (Vec<String>, Value) {
    (keys.iter().map(|s| (*s).to_owned()).collect(), value)
}

fn home_path(variable: &str, default: &str) -> anyhow::Result<PathBuf> {
    let path = match std::env::var_os(variable).filter(|v| !variable.is_empty() && !v.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => crate::platform::home_dir().join(default),
    };
    anyhow::ensure!(path.is_absolute(), "{variable} must be an absolute path");
    Ok(path)
}

fn config_home() -> anyhow::Result<PathBuf> {
    home_path("XDG_CONFIG_HOME", ".config")
}

fn pi_models(models: &[FrameworkModel], route_base: Option<&str>) -> Value {
    let entries: Vec<_> = models
        .iter()
        .map(|m| {
            let mut model = json!({
                "id": m.id,
                "name": m.name,
                "input": if m.supports_image { vec!["text", "image"] } else { vec!["text"] },
                "contextWindow": m.context_window,
                "maxTokens": m.max_tokens,
                "reasoning": !m.efforts.is_empty(),
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
            });
            let Some(base) = route_base else {
                return model;
            };
            let api = match m.protocol {
                crate::provider::ProviderProtocol::OpenAiChat => "openai-completions",
                crate::provider::ProviderProtocol::OpenAiResponses => "openai-responses",
                crate::provider::ProviderProtocol::AnthropicMessages => "anthropic-messages",
                crate::provider::ProviderProtocol::GoogleGemini => "google-gemini",
            };
            let base_url = if m.protocol == crate::provider::ProviderProtocol::AnthropicMessages {
                base.trim_end_matches("/v1")
            } else {
                base
            };
            model["api"] = json!(api);
            model["baseUrl"] = json!(base_url);
            model
        })
        .collect();
    json!(entries)
}
