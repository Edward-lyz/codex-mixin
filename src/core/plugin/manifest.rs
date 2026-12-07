use std::collections::BTreeMap;

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::ProviderProtocol;

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const MANIFEST_FILE_NAME: &str = "mixin-plugin.json";

const MAX_PLUGIN_ID_LEN: usize = 64;
const MAX_DISPLAY_NAME_LEN: usize = 128;
const MAX_DESCRIPTION_LEN: usize = 1024;
const MAX_SETTINGS_FIELDS: usize = 64;
const MAX_UI_ACTIONS: usize = 32;
const MAX_RULES_PER_KIND: usize = 128;
const MAX_NET_HOSTS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Provider,
    Middleware,
    Observer,
    Probe,
    Agent,
    Tools,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginRuntimeKind {
    /// Executed directly inside Rust with zero child processes.
    Declarative,
    /// Executed inside an isolated Node.js child process over stdin/stdout NDJSON JSON-RPC.
    NodeStdio,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct RuntimeSpec {
    pub kind: PluginRuntimeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ProviderCapability {
    pub provider_id: String,
    pub display_name: String,
    #[serde(
        default = "default_openai_chat",
        deserialize_with = "deserialize_plugin_protocol"
    )]
    pub protocol: ProviderProtocol,
    pub base_url: String,
    #[serde(default = "default_chat_api_path")]
    pub api_path: String,
    /// When true, the plugin returns request headers/URLs and Rust handles HTTP/SSE natively.
    #[serde(default = "default_true")]
    pub fast_path_http: bool,
    #[serde(default)]
    pub supports_quota: bool,
    #[serde(default)]
    pub supports_auth_login: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website_url: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookStage {
    BeforeRequest,
    OnStreamEvent,
    OnTurnFinished,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct ProbeCapability {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_daily_probes")]
    pub max_daily_probes: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AgentTemplateCapability {
    pub id: String,
    pub name: String,
    pub config_format: String,
    pub relative_config_path: String,
    #[serde(default)]
    pub managed_fields: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct PluginCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderCapability>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<HookStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentTemplateCapability>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretAccess {
    #[default]
    None,
    OwnNamespace,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct PluginPermissions {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net_hosts: Vec<String>,
    #[serde(default)]
    pub secrets: SecretAccess,
    #[serde(default)]
    pub read_body: bool,
    #[serde(default)]
    pub mutate_body: bool,
    #[serde(default)]
    pub fs_data: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingFieldKind {
    Text,
    Secret,
    Boolean,
    Number,
    Select,
    StringList,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct SettingOption {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct SettingField {
    pub key: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub kind: SettingFieldKind,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<SettingOption>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UiSlot {
    QuotaWall,
    ProviderBadge,
    DashboardCard,
    PluginDetail,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct UiActionSpec {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub dangerous: bool,
    #[serde(default)]
    pub requires_target_model: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct UiSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<UiSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<UiActionSpec>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionAction {
    #[default]
    MaskReversible,
    MaskPermanent,
    Reject,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct RedactionRuleSpec {
    pub id: String,
    pub label: String,
    pub kind_tag: String,
    pub pattern: String,
    #[serde(default)]
    pub action: RedactionAction,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ParamOverrideSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_pattern: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub set_fields: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepend_system_prompt: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct StreamFilterSpec {
    #[serde(default)]
    pub strip_think_tags: bool,
    #[serde(default)]
    pub guard_empty_reply: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct HealthObserverSpec {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_failure_threshold")]
    pub consecutive_failures_degraded: u32,
    #[serde(default = "default_ttft_threshold_ms")]
    pub slow_ttft_ms: u64,
    #[serde(default = "default_cooldown_secs")]
    pub degraded_ttl_secs: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct DeclarativeSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redaction_rules: Vec<RedactionRuleSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub param_overrides: Vec<ParamOverrideSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_filter: Option<StreamFilterSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_observer: Option<HealthObserverSpec>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct PluginManifest {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_zh: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<PluginKind>,
    pub runtime: RuntimeSpec,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    #[serde(default)]
    pub permissions: PluginPermissions,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings_schema: Vec<SettingField>,
    #[serde(default)]
    pub ui: UiSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declarative: Option<DeclarativeSpec>,
}

impl PluginManifest {
    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.schema_version == MANIFEST_SCHEMA_VERSION,
            "unsupported plugin manifest schema_version: {}",
            self.schema_version
        );
        validate_plugin_id(&self.id)?;
        ensure!(
            !self.name.trim().is_empty() && self.name.len() <= MAX_DISPLAY_NAME_LEN,
            "plugin name must be 1..={MAX_DISPLAY_NAME_LEN} bytes"
        );
        ensure!(
            !self.version.trim().is_empty() && self.version.len() <= 64,
            "plugin version must be non-empty"
        );
        ensure!(
            !self.description.trim().is_empty() && self.description.len() <= MAX_DESCRIPTION_LEN,
            "plugin description must be 1..={MAX_DESCRIPTION_LEN} bytes"
        );
        ensure!(
            !self.kinds.is_empty(),
            "plugin must declare at least one kind"
        );
        self.validate_runtime()?;
        self.validate_capabilities()?;
        self.validate_permissions_and_ui()?;
        Ok(())
    }

    fn validate_runtime(&self) -> anyhow::Result<()> {
        match self.runtime.kind {
            PluginRuntimeKind::Declarative => {
                ensure!(
                    self.runtime.entry.is_none(),
                    "declarative plugins must not declare an executable entry"
                );
            }
            PluginRuntimeKind::NodeStdio => {
                let entry = self
                    .runtime
                    .entry
                    .as_deref()
                    .context("node_stdio plugin requires runtime.entry")?;
                validate_relative_plugin_path(entry)?;
            }
        }
        Ok(())
    }

    fn validate_capabilities(&self) -> anyhow::Result<()> {
        if let Some(provider) = &self.capabilities.provider {
            validate_plugin_id(&provider.provider_id)?;
            ensure!(
                !provider.display_name.trim().is_empty(),
                "provider display_name must not be empty"
            );
            let parsed = url::Url::parse(&provider.base_url)
                .context("provider base_url must be a valid URL")?;
            ensure!(
                matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some(),
                "provider base_url must use http or https"
            );
            ensure!(
                provider.api_path.starts_with('/'),
                "provider api_path must start with '/'"
            );
        }
        if let Some(declarative) = &self.declarative {
            ensure!(
                declarative.redaction_rules.len() <= MAX_RULES_PER_KIND,
                "too many declarative redaction rules"
            );
            ensure!(
                declarative.param_overrides.len() <= MAX_RULES_PER_KIND,
                "too many declarative param override rules"
            );
            for rule in &declarative.redaction_rules {
                validate_plugin_id(&rule.id)?;
                ensure!(
                    !rule.kind_tag.is_empty()
                        && rule.kind_tag.len() <= 16
                        && rule
                            .kind_tag
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
                    "invalid redaction kind_tag: {}",
                    rule.kind_tag
                );
                regex::Regex::new(&rule.pattern)
                    .with_context(|| format!("invalid redaction regex in rule {}", rule.id))?;
            }
        }
        if let Some(agent) = &self.capabilities.agent {
            validate_plugin_id(&agent.id)?;
            validate_relative_plugin_path(&agent.relative_config_path)?;
        }
        Ok(())
    }

    fn validate_permissions_and_ui(&self) -> anyhow::Result<()> {
        ensure!(
            self.permissions.net_hosts.len() <= MAX_NET_HOSTS,
            "too many net_hosts permissions"
        );
        for host in &self.permissions.net_hosts {
            ensure!(
                !host.trim().is_empty()
                    && host.len() <= 253
                    && !host.contains('/')
                    && !host.contains(char::is_whitespace),
                "invalid net_hosts entry: {host}"
            );
        }
        ensure!(
            self.settings_schema.len() <= MAX_SETTINGS_FIELDS,
            "too many settings_schema fields"
        );
        for field in &self.settings_schema {
            validate_setting_key(&field.key)?;
        }
        ensure!(
            self.ui.actions.len() <= MAX_UI_ACTIONS,
            "too many ui actions"
        );
        for action in &self.ui.actions {
            validate_setting_key(&action.id)?;
        }
        Ok(())
    }
}

pub fn validate_plugin_id(id: &str) -> anyhow::Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= MAX_PLUGIN_ID_LEN,
        "plugin id must be 1..={MAX_PLUGIN_ID_LEN} characters"
    );
    let mut bytes = id.bytes();
    let first = bytes.next().unwrap_or_default();
    ensure!(
        first.is_ascii_lowercase() || first.is_ascii_digit(),
        "plugin id must start with an ASCII lowercase letter or digit: {id}"
    );
    ensure!(
        bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')),
        "plugin id contains disallowed characters: {id}"
    );
    Ok(())
}

pub fn validate_setting_key(key: &str) -> anyhow::Result<()> {
    ensure!(
        !key.is_empty() && key.len() <= 64,
        "key must be 1..=64 characters"
    );
    ensure!(
        key.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')),
        "key contains disallowed characters: {key}"
    );
    Ok(())
}

pub fn validate_relative_plugin_path(raw: &str) -> anyhow::Result<()> {
    ensure!(
        !raw.is_empty()
            && !raw.starts_with('/')
            && !raw.starts_with('\\')
            && !raw.contains('\\')
            && !raw
                .split('/')
                .any(|part| part.is_empty() || part == ".." || part == "."),
        "plugin relative path must not escape the plugin directory: {raw}"
    );
    Ok(())
}

fn default_openai_chat() -> ProviderProtocol {
    ProviderProtocol::OpenAiChat
}

fn deserialize_plugin_protocol<'de, D>(deserializer: D) -> Result<ProviderProtocol, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "openai_chat" | "open_ai_chat" | "chat_completions" => Ok(ProviderProtocol::OpenAiChat),
        "openai_responses" | "open_ai_responses" | "responses" => {
            Ok(ProviderProtocol::OpenAiResponses)
        }
        "anthropic_messages" | "anthropic" => Ok(ProviderProtocol::AnthropicMessages),
        "google_gemini" | "gemini" => Ok(ProviderProtocol::GoogleGemini),
        other => Err(serde::de::Error::custom(format!(
            "unsupported plugin provider protocol `{other}`"
        ))),
    }
}

fn default_chat_api_path() -> String {
    "/chat/completions".to_owned()
}

fn default_true() -> bool {
    true
}

fn default_daily_probes() -> u32 {
    24
}

fn default_failure_threshold() -> u32 {
    3
}

fn default_ttft_threshold_ms() -> u64 {
    15_000
}

fn default_cooldown_secs() -> u64 {
    600
}
