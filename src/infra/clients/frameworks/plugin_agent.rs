//! Plugin-defined agent configuration adapter backed by the transactional
//! framework patch journal (`engine`).

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, ensure};
use serde_json::{Map, Value, json};

use crate::clients::IntegrationStatus;
use crate::plugin::{
    AgentConfigFormat, AgentConfigRoot, AgentFieldPatchSpec, AgentFilePatchSpec,
    AgentTemplateCapability, RenderedAgentPatches, is_protected_home_entry,
    validate_agent_file_patch, validate_agent_launch_env, validate_plugin_id,
};
use crate::provider::ProviderProtocol;

use super::{FrameworkModel, PROVIDER, config_home, engine};

struct TemplateContext<'a> {
    base: &'a str,
    base_v1: String,
    key: &'a str,
    default_model: &'a str,
    default_model_name: &'a str,
    models: &'a [FrameworkModel],
    model_template: Option<&'a Value>,
    settings: &'a BTreeMap<String, Value>,
}

pub fn manifest_path(id: &str, state: &Path) -> anyhow::Result<PathBuf> {
    validate_plugin_id(id)?;
    Ok(state
        .join("framework-integrations")
        .join(format!("{id}.json")))
}

pub fn status(cap: &AgentTemplateCapability, manifest: &Path) -> anyhow::Result<IntegrationStatus> {
    let free_owned: Vec<Vec<&str>> = cap
        .free_fields
        .iter()
        .map(|path| path.iter().map(String::as_str).collect())
        .collect();
    let free_refs: Vec<&[&str]> = free_owned.iter().map(Vec::as_slice).collect();
    let state = match validate_journal_entries(manifest)
        .and_then(|()| engine::is_managed_except(manifest, &free_refs))
    {
        Ok(true) => "managed",
        Ok(false) => "unmanaged",
        Err(error) => {
            return Ok(IntegrationStatus {
                state: if manifest.exists() { "drift" } else { "error" },
                mode: Some("plugin"),
                detail: super::DETAIL,
                error: Some(format!("{error:#}")),
            });
        }
    };
    Ok(IntegrationStatus {
        state,
        mode: Some("plugin"),
        detail: super::DETAIL,
        error: None,
    })
}

pub fn install_declarative(
    cap: &AgentTemplateCapability,
    settings: &BTreeMap<String, Value>,
    manifest: &Path,
    base: &str,
    key: &str,
    models: &[FrameworkModel],
) -> anyhow::Result<()> {
    let files = if !cap.files.is_empty() {
        cap.files.clone()
    } else if let (Some(format), Some(path)) = (cap.config_format, cap.relative_config_path.clone())
    {
        let fields = cap
            .managed_fields
            .iter()
            .map(|(k, v)| {
                let path: Vec<String> = k
                    .split('.')
                    .filter(|seg| !seg.is_empty())
                    .map(str::to_owned)
                    .collect();
                AgentFieldPatchSpec {
                    path: if path.is_empty() {
                        vec![k.clone()]
                    } else {
                        path
                    },
                    value: v.clone(),
                }
            })
            .collect();
        vec![AgentFilePatchSpec {
            root: AgentConfigRoot::Home,
            root_env: None,
            relative_path: path,
            format,
            fields,
            remove_fields: Vec::new(),
        }]
    } else {
        Vec::new()
    };
    let rendered = RenderedAgentPatches {
        files,
        launch_env: cap.launch_env.clone(),
        default_model: models.first().map(|m| m.id.clone()),
    };
    install_rendered(cap, rendered, settings, manifest, base, key, models)
}

pub fn install_rendered(
    cap: &AgentTemplateCapability,
    rendered: RenderedAgentPatches,
    settings: &BTreeMap<String, Value>,
    manifest: &Path,
    base: &str,
    key: &str,
    models: &[FrameworkModel],
) -> anyhow::Result<()> {
    ensure!(
        !models.is_empty(),
        "no selected models are available for {}",
        cap.id
    );
    if manifest.exists() {
        let current = status(cap, manifest)?;
        ensure!(
            current.state == "managed",
            "integration requires attention; disconnect and reconnect {}",
            cap.id
        );
        return Ok(());
    }
    validate_agent_launch_env(&rendered.launch_env)?;
    let default_model = rendered
        .default_model
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or(&models[0].id);
    let default_model_name = models
        .iter()
        .find(|m| m.id == default_model)
        .map_or(models[0].name.as_str(), |m| m.name.as_str());
    let ctx = TemplateContext {
        base,
        base_v1: format!("{base}/v1"),
        key,
        default_model,
        default_model_name,
        models,
        model_template: cap.model_template.as_ref(),
        settings,
    };

    let mut patches = Vec::with_capacity(rendered.files.len() + 1);
    for file in &rendered.files {
        let path = resolve_and_validate_target(file, manifest)?;
        let format = map_format(file.format);
        let mut fields = Vec::with_capacity(file.fields.len());
        for field in &file.fields {
            let rendered_val = render_value(&field.value, &ctx);
            if file.format == AgentConfigFormat::Env {
                let text = rendered_val
                    .as_str()
                    .context("env agent file patch value must be a string")?;
                ensure!(
                    !text.chars().any(char::is_control),
                    "env value for {} contains control characters",
                    field.path.join(".")
                );
            }
            fields.push((field.path.clone(), rendered_val));
        }
        patches.push(engine::Patch {
            path,
            format,
            fields,
            remove_fields: file.remove_fields.clone(),
        });
    }
    if !rendered.launch_env.is_empty() {
        let mut env_obj = Map::new();
        for (name, raw) in &rendered.launch_env {
            let rendered_val = render_string(raw, &ctx);
            ensure!(
                !rendered_val.chars().any(char::is_control),
                "rendered launch_env value for {name} contains control characters"
            );
            env_obj.insert(name.clone(), Value::String(rendered_val));
        }
        patches.push(engine::Patch {
            path: manifest.with_extension("launch.json"),
            format: engine::Format::Json,
            fields: vec![(
                Vec::new(),
                json!({"environment": Value::Object(env_obj), "model": default_model}),
            )],
            remove_fields: Vec::new(),
        });
    }
    ensure!(
        !patches.is_empty(),
        "plugin agent `{}` produced no configuration patches",
        cap.id
    );
    engine::apply(manifest, patches)
}

pub fn remove(cap: &AgentTemplateCapability, manifest: &Path) -> anyhow::Result<()> {
    validate_journal_entries(manifest)?;
    let free_owned: Vec<Vec<&str>> = cap
        .free_fields
        .iter()
        .map(|path| path.iter().map(String::as_str).collect())
        .collect();
    let free_refs: Vec<&[&str]> = free_owned.iter().map(Vec::as_slice).collect();
    engine::verify_removable(manifest, &free_refs)?;
    engine::remove_except(manifest, &free_refs)
}

pub fn launch_environment(
    cap: &AgentTemplateCapability,
    manifest: &Path,
) -> anyhow::Result<(BTreeMap<String, String>, Option<String>)> {
    let current = status(cap, manifest)?;
    ensure!(
        current.state == "managed",
        "connect {} before starting a managed session",
        cap.id
    );
    let path = manifest.with_extension("launch.json");
    if !path.exists() {
        return Ok((BTreeMap::new(), None));
    }
    let record = engine::read_config(&path, engine::Format::Json)?;
    let environment = record["environment"]
        .as_object()
        .context("invalid managed launch environment")?;
    let mut env_map = BTreeMap::new();
    for (name, value) in environment {
        let val = value.as_str().context("invalid managed launch value")?;
        env_map.insert(name.clone(), val.to_owned());
    }
    validate_agent_launch_env(&env_map)?;
    let model = record
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok((env_map, model))
}

fn resolve_canonical_path(path: &Path) -> anyhow::Result<PathBuf> {
    let mut existing = Some(path);
    let mut suffix = Vec::new();
    while let Some(cur) = existing {
        match std::fs::symlink_metadata(cur) {
            Ok(_) => {
                let mut base = std::fs::canonicalize(cur)
                    .with_context(|| format!("canonicalize {}", cur.display()))?;
                for part in suffix.into_iter().rev() {
                    base.push(part);
                }
                return Ok(base);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = cur
                    .file_name()
                    .with_context(|| format!("missing filename component in {}", cur.display()))?;
                suffix.push(name.to_os_string());
                existing = cur.parent();
            }
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", cur.display()));
            }
        }
    }
    anyhow::bail!("path has no existing ancestor: {}", path.display())
}

fn validate_protected_target(
    resolved_target: &Path,
    home: &Path,
    sanctioned: &[&Path],
    manifest: &Path,
) -> anyhow::Result<()> {
    if let Ok(rel_home) = resolved_target.strip_prefix(home)
        && let Some(Component::Normal(first)) = rel_home.components().next()
        && first.to_str().is_some_and(is_protected_home_entry)
    {
        anyhow::bail!(
            "plugin agent target points to protected path: {}",
            resolved_target.display()
        );
    }
    let config_path =
        resolve_canonical_path(&std::path::absolute(crate::config::stored_config_path())?)?;
    let mut config_key_path = config_path.as_os_str().to_os_string();
    config_key_path.push(".key");
    let config_key_path = PathBuf::from(config_key_path);
    ensure!(
        resolved_target != config_path && resolved_target != config_key_path,
        "plugin agent target cannot overwrite gateway configuration: {}",
        resolved_target.display()
    );
    if let Some(cfg_dir) = config_path.parent() {
        ensure!(
            !resolved_target.starts_with(cfg_dir.join("native-plugins"))
                && !resolved_target.starts_with(cfg_dir.join("framework-integrations")),
            "plugin agent target cannot overwrite mixin state directory: {}",
            resolved_target.display()
        );
        if !sanctioned.iter().any(|root| root.starts_with(cfg_dir)) {
            ensure!(
                resolved_target != cfg_dir && !resolved_target.starts_with(cfg_dir),
                "plugin agent target cannot overwrite mixin config directory: {}",
                resolved_target.display()
            );
        }
    }
    if let Some(manifest_dir) = manifest.parent() {
        let resolved_manifest_dir = resolve_canonical_path(manifest_dir)?;
        ensure!(
            resolved_target != resolved_manifest_dir
                && !resolved_target.starts_with(&resolved_manifest_dir),
            "plugin agent target cannot overwrite framework integration journals: {}",
            resolved_target.display()
        );
    }
    Ok(())
}

fn validate_sanctioned_target_path(
    target: &Path,
    expected_root: Option<&Path>,
    manifest: &Path,
) -> anyhow::Result<PathBuf> {
    engine::validate_path(target)?;
    let resolved_target = resolve_canonical_path(target)?;
    let home = resolve_canonical_path(&crate::platform::home_dir_required()?)?;
    let xdg = resolve_canonical_path(&config_home()?)?;
    let app = resolve_canonical_path(&crate::platform::framework_app_root()?)?;
    let sanctioned = [home.as_path(), xdg.as_path(), app.as_path()];

    if let Some(root) = expected_root {
        engine::validate_path(root)?;
        let resolved_root = resolve_canonical_path(root)?;
        ensure!(
            sanctioned
                .iter()
                .any(|allowed| resolved_root.starts_with(allowed)),
            "plugin agent root escapes sanctioned client directories: {}",
            resolved_root.display()
        );
        ensure!(
            resolved_target.starts_with(&resolved_root) && resolved_target != resolved_root,
            "plugin agent target escapes configured root: {}",
            resolved_target.display()
        );
    }
    ensure!(
        sanctioned
            .iter()
            .any(|allowed| resolved_target.starts_with(allowed) && resolved_target != *allowed),
        "plugin agent target escapes sanctioned client directories: {}",
        resolved_target.display()
    );
    validate_protected_target(&resolved_target, &home, &sanctioned, manifest)?;
    Ok(resolved_target)
}

fn resolve_and_validate_target(
    file: &AgentFilePatchSpec,
    manifest: &Path,
) -> anyhow::Result<PathBuf> {
    validate_agent_file_patch(file)?;
    let root = resolve_root(file.root, file.root_env.as_deref())?;
    let target = root.join(&file.relative_path);
    validate_sanctioned_target_path(&target, Some(&root), manifest)
}

fn validate_journal_entries(manifest: &Path) -> anyhow::Result<()> {
    let launch_path = manifest.with_extension("launch.json");
    for path in engine::entry_paths(manifest)? {
        if path == launch_path {
            engine::validate_path(&path)?;
        } else {
            validate_sanctioned_target_path(&path, None, manifest)?;
        }
    }
    Ok(())
}

fn resolve_root(root: AgentConfigRoot, root_env: Option<&str>) -> anyhow::Result<PathBuf> {
    if let Some(var) = root_env
        && let Some(val) = std::env::var_os(var).filter(|v| !v.is_empty())
    {
        let path = PathBuf::from(val);
        ensure!(path.is_absolute(), "{var} must be an absolute path");
        return Ok(path);
    }
    match root {
        AgentConfigRoot::Home => crate::platform::home_dir_required(),
        AgentConfigRoot::XdgConfig => config_home(),
        AgentConfigRoot::AppConfig => crate::platform::framework_app_root(),
    }
}

fn map_format(format: AgentConfigFormat) -> engine::Format {
    match format {
        AgentConfigFormat::Json => engine::Format::Json,
        AgentConfigFormat::Yaml => engine::Format::Yaml,
        AgentConfigFormat::Toml => engine::Format::Toml,
        AgentConfigFormat::Env => engine::Format::Env,
    }
}

fn render_value(value: &Value, ctx: &TemplateContext<'_>) -> Value {
    match value {
        Value::String(raw) => render_string_or_exact(raw, ctx),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| render_value(item, ctx)).collect())
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(render_string(k, ctx), render_value(v, ctx));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn render_string_or_exact(raw: &str, ctx: &TemplateContext<'_>) -> Value {
    match raw {
        "{{$models}}" => Value::Array(
            ctx.models
                .iter()
                .map(|model| render_model_entry(model, ctx))
                .collect(),
        ),
        "{{$models_map}}" => {
            let mut out = Map::new();
            for model in ctx.models {
                out.insert(model.id.clone(), render_model_entry(model, ctx));
            }
            Value::Object(out)
        }
        "{{$model_ids}}" => Value::Array(
            ctx.models
                .iter()
                .map(|model| Value::String(model.id.clone()))
                .collect(),
        ),
        _ => {
            if let Some(setting_key) = raw
                .strip_prefix("{{setting.")
                .and_then(|rest| rest.strip_suffix("}}"))
                && !setting_key.contains("{{")
            {
                return ctx
                    .settings
                    .get(setting_key)
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new()));
            }
            Value::String(render_string(raw, ctx))
        }
    }
}

fn render_string(raw: &str, ctx: &TemplateContext<'_>) -> String {
    let mut out = raw
        .replace("{{base_url_v1}}", &ctx.base_v1)
        .replace("{{base_url}}", ctx.base)
        .replace("{{api_key}}", ctx.key)
        .replace("{{default_model_name}}", ctx.default_model_name)
        .replace("{{default_model}}", ctx.default_model)
        .replace("{{provider}}", PROVIDER);
    for (k, v) in ctx.settings {
        let token = format!("{{{{setting.{k}}}}}");
        if out.contains(&token) {
            out = out.replace(&token, &setting_value_to_string(v));
        }
    }
    out
}

fn render_model_entry(model: &FrameworkModel, ctx: &TemplateContext<'_>) -> Value {
    let api = protocol_api_slug(model.protocol);
    let protocol = protocol_slug(model.protocol);
    let model_base = if model.protocol == ProviderProtocol::AnthropicMessages {
        ctx.base
    } else {
        ctx.base_v1.as_str()
    };
    let Some(tpl) = ctx.model_template else {
        return json!({
            "id": model.id,
            "name": model.name,
            "api": api,
            "protocol": protocol,
            "base_url": model_base,
            "context_window": model.context_window,
            "max_tokens": model.max_tokens,
            "supports_image": model.supports_image,
            "reasoning": !model.efforts.is_empty(),
        });
    };
    render_model_template_value(tpl, model, api, protocol, model_base, ctx)
}

fn render_model_template_value(
    value: &Value,
    model: &FrameworkModel,
    api: &str,
    protocol: &str,
    model_base: &str,
    ctx: &TemplateContext<'_>,
) -> Value {
    match value {
        Value::String(raw) => match raw.as_str() {
            "{{model.context_window}}" => json!(model.context_window),
            "{{model.max_tokens}}" => json!(model.max_tokens),
            "{{model.supports_image}}" => json!(model.supports_image),
            "{{model.reasoning}}" => json!(!model.efforts.is_empty()),
            "{{model.efforts}}" => json!(model.efforts),
            _ => {
                let text = render_string(raw, ctx)
                    .replace("{{model.id}}", &model.id)
                    .replace("{{model.name}}", &model.name)
                    .replace("{{model.api}}", api)
                    .replace("{{model.protocol}}", protocol)
                    .replace("{{model.base_url}}", model_base)
                    .replace(
                        "{{model.context_window}}",
                        &model.context_window.to_string(),
                    )
                    .replace("{{model.max_tokens}}", &model.max_tokens.to_string())
                    .replace(
                        "{{model.supports_image}}",
                        &model.supports_image.to_string(),
                    )
                    .replace(
                        "{{model.reasoning}}",
                        &(!model.efforts.is_empty()).to_string(),
                    );
                Value::String(text)
            }
        },
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| {
                    render_model_template_value(item, model, api, protocol, model_base, ctx)
                })
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(
                    render_string(k, ctx),
                    render_model_template_value(v, model, api, protocol, model_base, ctx),
                );
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn protocol_api_slug(protocol: ProviderProtocol) -> &'static str {
    match protocol {
        ProviderProtocol::OpenAiChat => "openai-completions",
        ProviderProtocol::OpenAiResponses => "openai-responses",
        ProviderProtocol::AnthropicMessages => "anthropic-messages",
        ProviderProtocol::GoogleGemini => "google-gemini",
    }
}

fn protocol_slug(protocol: ProviderProtocol) -> &'static str {
    match protocol {
        ProviderProtocol::OpenAiChat => "openai_chat",
        ProviderProtocol::OpenAiResponses => "openai_responses",
        ProviderProtocol::AnthropicMessages => "anthropic_messages",
        ProviderProtocol::GoogleGemini => "google_gemini",
    }
}

fn setting_value_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}
