use std::{collections::BTreeMap, future::Future, path::Path, time::Duration};

use anyhow::{Context, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use super::accounts::account_slot;
use crate::plugin::negotiation::origin;
use crate::plugin_host::{
    LoadedPlugin, SHARED_SIDECAR_POOL, load_plugin, now_ms, root,
    store::{
        AccountChange, change_account_profile, commit_credential, credential_snapshot,
        parse_credential_update,
    },
};

const MAX_INTERACTIONS: usize = 12;
const MAX_INPUT_BYTES: usize = 4096;
const MAX_FLOW_TIME: Duration = Duration::from_secs(300);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(3);

pub enum AuthInteraction {
    Text {
        message: String,
        secret: bool,
        options: Vec<AuthOption>,
    },
    Authorize {
        url: String,
        user_code: Option<String>,
    },
}

#[derive(Deserialize)]
pub struct AuthOption {
    pub label: String,
    pub value: String,
}

#[derive(Deserialize)]
struct Prompt {
    key: String,
    message: String,
    #[serde(rename = "type")]
    kind: PromptKind,
    #[serde(default)]
    options: Vec<AuthOption>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PromptKind {
    Text,
    Password,
    Select,
}

#[derive(Deserialize)]
struct Authorization {
    session: String,
    flow: AuthFlow,
    authorization_url: Option<String>,
    user_code: Option<String>,
    expires_at_ms: u64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AuthFlow {
    Auto,
    Code,
    Device,
    Direct,
}

pub async fn sign_in_account<F, Fut>(
    id: &str,
    purpose: Option<&str>,
    method: &str,
    profile: Option<&str>,
    mut interact: F,
) -> anyhow::Result<Value>
where
    F: FnMut(AuthInteraction) -> Fut,
    Fut: Future<Output = anyhow::Result<String>>,
{
    crate::plugin::validate_setting_key(method)?;
    if let Some(profile) = profile {
        crate::plugin::validate_plugin_id(profile)?;
    }
    let root = root()?;
    let plugin = load_plugin(&root, id)?;
    plugin.activation()?.permits("auth.interactive@1")?;
    let slot = account_slot(&plugin, purpose)?;
    ensure!(
        plugin.credential_keys("auth.callback")?.contains(&slot),
        "permission_denied: interactive authentication credential"
    );
    let _pin = SHARED_SIDECAR_POOL.pin_for_auth(&root, &plugin).await?;
    let snapshot = credential_snapshot(&root, id, &slot)?;
    let host_deadline = now_ms().saturating_add(MAX_FLOW_TIME.as_millis() as u64);
    let attempt = uuid::Uuid::new_v4().to_string();
    let context = json!({
        "method": method, "purpose": slot, "attempt_id": attempt,
        "credential_revision": snapshot.revision
    });
    let mut authorization = None;
    let task = async {
        let inputs = gather_inputs(&root, &plugin, &context, &mut interact).await?;
        let mut request = context.clone();
        request["inputs"] = json!(inputs);
        let raw = SHARED_SIDECAR_POOL
            .call_plugin(&root, &plugin, "auth.authorize", request)
            .await?;
        let response: Authorization = serde_json::from_value(raw)
            .map_err(|_| anyhow::anyhow!("invalid authorization response"))?;
        ensure!(
            valid_text(&response.session, 1024),
            "invalid authorization session"
        );
        authorization = Some(response.session.clone());
        let deadline = response.expires_at_ms.min(host_deadline);
        ensure!(now_ms() < deadline, "authorization expired");
        let finish = finish_authorization(&root, &plugin, &context, response, &mut interact);
        let result = tokio::time::timeout(
            Duration::from_millis(deadline.saturating_sub(now_ms())),
            finish,
        )
        .await
        .context("authorization expired")??;
        if let Some(profile) = profile {
            ensure!(now_ms() < deadline, "expired credential transaction");
            let (value, expires_at_ms) = parse_credential_update(&slot, &snapshot, &result)?;
            change_account_profile(
                &root,
                &plugin,
                &slot,
                profile,
                AccountChange::Import {
                    value: value.to_owned(),
                    expires_at_ms,
                    expected: Some(snapshot.clone()),
                },
            )?;
        } else {
            commit_credential(
                &root,
                &plugin,
                &slot,
                "auth.callback",
                &snapshot,
                result,
                deadline,
            )?;
        }
        Ok::<_, anyhow::Error>(json!({"plugin_id":id,"slot":slot,"committed":true}))
    };
    let result = tokio::select! {
        result = tokio::time::timeout(MAX_FLOW_TIME, task) => result.context("authorization expired").and_then(|result| result),
        _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("authorization cancelled")),
    };
    if result.is_err() {
        let mut cancellation = context;
        cancellation["session"] = json!(authorization);
        let _ = SHARED_SIDECAR_POOL
            .call_plugin_with_timeout(
                &root,
                &plugin,
                "auth.cancel_authorization",
                cancellation,
                CANCEL_TIMEOUT,
            )
            .await;
    }
    result
}

async fn gather_inputs<F, Fut>(
    root: &Path,
    plugin: &LoadedPlugin,
    context: &Value,
    interact: &mut F,
) -> anyhow::Result<BTreeMap<String, String>>
where
    F: FnMut(AuthInteraction) -> Fut,
    Fut: Future<Output = anyhow::Result<String>>,
{
    let mut inputs = BTreeMap::new();
    for _ in 0..MAX_INTERACTIONS {
        let mut request = context.clone();
        request["inputs"] = json!(inputs);
        let result = SHARED_SIDECAR_POOL
            .call_plugin(root, plugin, "auth.prompt", request)
            .await?;
        if result.get("prompt").is_some_and(Value::is_null) {
            return Ok(inputs);
        }
        let prompt: Prompt = serde_json::from_value(result["prompt"].clone())
            .map_err(|_| anyhow::anyhow!("invalid authorization prompt"))?;
        crate::plugin::validate_setting_key(&prompt.key)?;
        ensure!(
            valid_text(&prompt.message, 512) && !inputs.contains_key(&prompt.key),
            "invalid or repeated authorization prompt"
        );
        let (value, accepted) = prompt_answer(root, plugin, context, interact, prompt).await?;
        if let Some(key) = accepted {
            inputs.insert(key, value);
        }
    }
    anyhow::bail!("authorization exceeded the available prompt attempts")
}

async fn prompt_answer<F, Fut>(
    root: &Path,
    plugin: &LoadedPlugin,
    context: &Value,
    interact: &mut F,
    prompt: Prompt,
) -> anyhow::Result<(String, Option<String>)>
where
    F: FnMut(AuthInteraction) -> Fut,
    Fut: Future<Output = anyhow::Result<String>>,
{
    let values = prompt
        .options
        .iter()
        .map(|option| option.value.clone())
        .collect::<Vec<_>>();
    let is_select = matches!(prompt.kind, PromptKind::Select);
    ensure!(
        is_select != prompt.options.is_empty()
            && prompt.options.len() <= 30
            && prompt
                .options
                .iter()
                .all(|option| valid_text(&option.label, 128) && valid_text(&option.value, 128)),
        "invalid authorization choice"
    );
    let value = interact(AuthInteraction::Text {
        message: prompt.message,
        secret: matches!(prompt.kind, PromptKind::Password),
        options: prompt.options,
    })
    .await?;
    ensure!(
        value.len() <= MAX_INPUT_BYTES,
        "authorization input is too long"
    );
    ensure!(
        !is_select || values.contains(&value),
        "invalid authorization choice"
    );
    let mut request = context.clone();
    request["key"] = json!(prompt.key);
    request["value"] = json!(value);
    let result = SHARED_SIDECAR_POOL
        .call_plugin(root, plugin, "auth.validate", request)
        .await?;
    let accepted = result["valid"]
        .as_bool()
        .context("invalid authorization validation")?;
    Ok((value, accepted.then_some(prompt.key)))
}

async fn finish_authorization<F, Fut>(
    root: &Path,
    plugin: &LoadedPlugin,
    context: &Value,
    authorization: Authorization,
    interact: &mut F,
) -> anyhow::Result<Value>
where
    F: FnMut(AuthInteraction) -> Fut,
    Fut: Future<Output = anyhow::Result<String>>,
{
    if !matches!(authorization.flow, AuthFlow::Direct) {
        let url = authorization
            .authorization_url
            .as_deref()
            .context("authorization URL missing")?;
        ensure!(
            valid_text(url, 8192)
                && plugin
                    .activation()?
                    .auth_origins
                    .contains(&origin(url, false)?),
            "permission_denied: authorization origin"
        );
        let parsed =
            url::Url::parse(url).map_err(|_| anyhow::anyhow!("invalid authorization URL"))?;
        ensure!(
            !parsed.query_pairs().any(|(key, _)| matches!(
                key.to_ascii_lowercase().as_str(),
                "access_token" | "refresh_token" | "client_secret" | "password"
            )),
            "authorization URL contains credentials"
        );
        let user_code = if matches!(authorization.flow, AuthFlow::Device) {
            let code = authorization
                .user_code
                .filter(|code| valid_text(code, 128))
                .context("device code missing")?;
            Some(code)
        } else {
            None
        };
        interact(AuthInteraction::Authorize {
            url: url.to_owned(),
            user_code,
        })
        .await?;
    }
    let mut request = context.clone();
    request["session"] = json!(authorization.session);
    if matches!(authorization.flow, AuthFlow::Code) {
        let code = interact(AuthInteraction::Text {
            message: "Authorization code".into(),
            secret: true,
            options: Vec::new(),
        })
        .await?;
        ensure!(
            valid_text(&code, MAX_INPUT_BYTES),
            "invalid authorization code"
        );
        request["code"] = json!(code);
    }
    SHARED_SIDECAR_POOL
        .call_plugin_with_timeout(root, plugin, "auth.callback", request, MAX_FLOW_TIME)
        .await
}

fn valid_text(value: &str, limit: usize) -> bool {
    !value.trim().is_empty() && value.len() <= limit && !value.chars().any(char::is_control)
}
