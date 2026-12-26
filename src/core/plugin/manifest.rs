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
const MAX_OPTION_HINTS: usize = 8;
const MAX_OPTION_HINT_BYTES: usize = 64;
const MAX_UI_ACTIONS: usize = 32;
const MAX_UI_PAGE_TITLE_LEN: usize = 128;
const MAX_UI_PAGE_ASSETS: usize = 16;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_purpose: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_affinity_header: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_id_headers: Vec<String>,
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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentConfigRoot {
    #[default]
    Home,
    XdgConfig,
    AppConfig,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentConfigFormat {
    Json,
    Yaml,
    Toml,
    Env,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AgentFieldPatchSpec {
    pub path: Vec<String>,
    pub value: Value,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AgentFilePatchSpec {
    #[serde(default)]
    pub root: AgentConfigRoot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_env: Option<String>,
    pub relative_path: String,
    pub format: AgentConfigFormat,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<AgentFieldPatchSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_fields: Vec<Vec<String>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AgentTemplateCapability {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_format: Option<AgentConfigFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_config_path: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub managed_fields: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<AgentFilePatchSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detect_binaries: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detect_home_bin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detect_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub free_fields: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub launch_env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_template: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_agents: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<AgentModelBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub own_models: Vec<AgentOwnModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<AgentLaunchSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<AgentLibrarySpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<AgentBaseSpec>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AgentBaseSpec {
    #[serde(default)]
    pub root: AgentConfigRoot,
    pub relative_path: String,
    pub format: AgentConfigFormat,
    pub fields: Vec<AgentBaseField>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AgentBaseField {
    pub key: String,
    pub path: Vec<String>,
    /// Projection is limited to public values explicitly listed here.
    pub values: Vec<Value>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AgentLibrarySpec {
    pub instructions: Option<String>,
    pub mcp: Option<String>,
    pub mcp_format: Option<String>,
    pub skills: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AgentModelBinding {
    /// One declared file in `files` whose field is journaled and may select a model.
    pub file: String,
    pub path: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_path: Option<Vec<String>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AgentOwnModel {
    pub value: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AgentLaunchSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_flag: Option<String>,
    /// Config files are resolved from the active journal by their declared relative path.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub config_args: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plain: Vec<String>,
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
    pub upstream_origins: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_origins: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub credentials: BTreeMap<String, Vec<String>>,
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

impl SettingField {
    pub(crate) fn validate_selection(&self, value: &Value) -> anyhow::Result<()> {
        let key = &self.key;
        let selected = value
            .as_str()
            .with_context(|| format!("setting `{key}` must be a string"))?;
        if self.options.iter().any(|option| option.value == selected) {
            return Ok(());
        }
        ensure!(
            !self.options.is_empty(),
            "setting `{key}` has no declared options"
        );
        // A pasted value may be private. Show only a bounded list of public
        // manifest choices, with JSON quoting so the exact value is reusable.
        let hint = if self.options.len() <= MAX_OPTION_HINTS
            && self
                .options
                .iter()
                .all(|o| o.value.len() <= MAX_OPTION_HINT_BYTES)
        {
            let choices = self.options.iter().map(|o| &o.value).collect::<Vec<_>>();
            serde_json::to_string(&choices)?
        } else {
            "(see settings_schema options in mixin-plugin.json)".to_owned()
        };
        anyhow::bail!("setting `{key}` must be one of the declared options {hint}")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UiSlot {
    ModelRow,
    QuotaWall,
    ProviderBadge,
    DashboardCard,
    PluginDetail,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct UiActionSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<Value>,
    /// First stable API: a closed, flat JSON Schema object (not arbitrary JSON Schema).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<super::negotiation::ActionSchema>,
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
    /// A plugin-packaged static page shown by a controlled host panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<UiPageSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panels: Vec<UiPanelSpec>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct UiPageSpec {
    pub title: String,
    /// Relative path (inside the plugin package) to the page HTML file.
    pub html: String,
    /// Relative paths to package-local stylesheets, loaded in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub styles: Vec<String>,
    /// Relative paths to package-local scripts, loaded in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scripts: Vec<String>,
    /// Package-local files the page can request through the sandbox bridge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub page_actions: Vec<UiPageAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<UiPageService>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct UiPanelSpec {
    pub id: String,
    pub slot: String,
    #[serde(flatten)]
    pub page: UiPageSpec,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct UiPageAction {
    pub id: String,
    pub menu: String,
    pub title: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct UiPageService {
    pub methods: Vec<String>,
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
    /// V2 maps a known rule control (e.g. "rule_email") to a declared public setting.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub setting_bindings: BTreeMap<String, String>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<super::extensions::Extension>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_api: Option<super::negotiation::ApiRange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional: Vec<String>,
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
            matches!(self.schema_version, MANIFEST_SCHEMA_VERSION | 2),
            "unsupported plugin manifest schema_version: {}",
            self.schema_version
        );
        ensure!(
            self.extensions.is_empty() || self.schema_version == 2,
            "extensions require schema_version 2"
        );
        if self.schema_version == 2 {
            super::negotiation::validate(self)?;
        }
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
            if let Some(header) = provider.session_affinity_header.as_deref() {
                validate_plugin_header_name(header, "session_affinity_header")?;
            }
            ensure!(
                provider.request_id_headers.len() <= 8,
                "too many request_id_headers"
            );
            let mut seen_headers = std::collections::HashSet::new();
            if let Some(affinity) = provider.session_affinity_header.as_deref() {
                seen_headers.insert(affinity.to_ascii_lowercase());
            }
            for header in &provider.request_id_headers {
                validate_plugin_header_name(header, "request_id_headers")?;
                ensure!(
                    seen_headers.insert(header.to_ascii_lowercase()),
                    "duplicate or conflicting header in request_id_headers: {header}"
                );
            }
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
            validate_agent_capability(agent, self.runtime.kind)?;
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
        if self.ui.page.is_some() || !self.ui.panels.is_empty() {
            ensure!(
                self.schema_version == 2
                    && self
                        .plugin_api
                        .as_ref()
                        .is_some_and(|api| api.max_minor >= 1),
                "ui.page requires schema_version 2 and plugin API 1.1"
            );
            if let Some(page) = &self.ui.page {
                validate_ui_page(page)?;
                if page.service.is_some() {
                    ensure!(
                        self.runtime.kind == PluginRuntimeKind::NodeStdio,
                        "ui.page.service requires node_stdio"
                    );
                }
            }
            ensure!(self.ui.panels.len() <= 8, "too many plugin panels");
            let mut panels = std::collections::BTreeSet::new();
            for panel in &self.ui.panels {
                validate_plugin_id(&panel.id)?;
                ensure!(panels.insert(&panel.id), "duplicate plugin panel id");
                ensure!(
                    matches!(
                        panel.slot.as_str(),
                        "agents" | "usage" | "settings" | "provider"
                    ),
                    "unknown plugin panel slot"
                );
                ensure!(
                    panel.page.replaces.is_none()
                        && panel.page.service.is_none()
                        && panel.page.page_actions.is_empty(),
                    "a plugin panel cannot replace a page, host a service, or declare menu actions"
                );
                validate_ui_page(&panel.page)?;
            }
        }
        Ok(())
    }
}

fn validate_ui_page(page: &UiPageSpec) -> anyhow::Result<()> {
    ensure!(
        !page.title.trim().is_empty()
            && page.title.len() <= MAX_UI_PAGE_TITLE_LEN
            && !page.title.chars().any(char::is_control),
        "ui.page.title must be 1..={MAX_UI_PAGE_TITLE_LEN} printable bytes"
    );
    validate_page_asset(&page.html, "html", "ui.page.html")?;
    ensure!(
        page.styles.len() <= MAX_UI_PAGE_ASSETS,
        "too many ui.page.styles entries"
    );
    for style in &page.styles {
        validate_page_asset(style, "css", "ui.page.styles")?;
    }
    ensure!(
        page.scripts.len() <= MAX_UI_PAGE_ASSETS,
        "too many ui.page.scripts entries"
    );
    for script in &page.scripts {
        validate_page_asset(script, "js", "ui.page.scripts")?;
    }
    ensure!(
        page.assets.len() <= MAX_UI_PAGE_ASSETS,
        "too many ui.page.assets entries"
    );
    for asset in &page.assets {
        validate_relative_plugin_path(asset)?;
        ensure!(asset.len() <= 256, "ui.page asset path exceeds 256 bytes");
    }
    if let Some(replaces) = &page.replaces {
        ensure!(
            matches!(replaces.as_str(), "context" | "routing" | "usage"),
            "unsupported page replacement"
        );
    }
    ensure!(page.page_actions.len() <= 8, "too many page actions");
    let mut actions = std::collections::BTreeSet::new();
    for action in &page.page_actions {
        validate_plugin_id(&action.id)?;
        ensure!(
            actions.insert(&action.id) && matches!(action.menu.as_str(), "provider" | "agent"),
            "invalid page action"
        );
        ensure!(
            !action.title.trim().is_empty()
                && action.title.len() <= MAX_UI_PAGE_TITLE_LEN
                && !action.title.chars().any(char::is_control),
            "invalid page action title"
        );
    }
    if let Some(service) = &page.service {
        ensure!(
            !service.methods.is_empty() && service.methods.len() <= 16,
            "page service must list 1 to 16 methods"
        );
        let mut methods = std::collections::BTreeSet::new();
        for method in &service.methods {
            validate_plugin_id(method)?;
            ensure!(methods.insert(method), "duplicate page service method");
        }
    }
    Ok(())
}

fn validate_page_asset(raw: &str, extension: &str, label: &str) -> anyhow::Result<()> {
    validate_relative_plugin_path(raw)?;
    let lower = raw.to_ascii_lowercase();
    ensure!(
        lower.len() > extension.len() + 1 && lower.ends_with(&format!(".{extension}")),
        "{label} must reference a relative .{extension} file: {raw}"
    );
    Ok(())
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
            && !raw.contains(':')
            && !raw.chars().any(char::is_control)
            && !raw
                .split('/')
                .any(|part| part.is_empty() || part == ".." || part == "."),
        "plugin relative path must not escape the plugin directory: {raw}"
    );
    Ok(())
}

pub fn is_protected_home_entry(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".codex-mixin"
            | ".ssh"
            | ".gnupg"
            | ".aws"
            | ".bashrc"
            | ".bash_profile"
            | ".zshrc"
            | ".zprofile"
            | ".profile"
            | ".zshenv"
    )
}

pub fn validate_agent_file_patch(spec: &AgentFilePatchSpec) -> anyhow::Result<()> {
    validate_relative_plugin_path(&spec.relative_path)?;
    if let Some(first) = spec.relative_path.split('/').next() {
        ensure!(
            !is_protected_home_entry(first),
            "agent file patch targets protected path: {}",
            spec.relative_path
        );
    }
    if let Some(root_env) = spec.root_env.as_deref() {
        validate_env_var_name(root_env, "agent file root_env")?;
        let upper = root_env.to_ascii_uppercase();
        ensure!(
            !crate::platform::is_forbidden_agent_launch_env(root_env)
                && !matches!(upper.as_str(), "PWD" | "TMPDIR" | "TEMP" | "TMP"),
            "forbidden agent file root_env variable: {root_env}"
        );
    }
    ensure!(
        !spec.fields.is_empty() || !spec.remove_fields.is_empty(),
        "agent file patch for {} must modify or remove at least one field",
        spec.relative_path
    );
    ensure!(spec.fields.len() <= 64, "too many agent file patch fields");
    ensure!(
        spec.remove_fields.len() <= 64,
        "too many agent file remove_fields"
    );
    for field in &spec.fields {
        validate_agent_field_path(&field.path, "agent field patch path")?;
        if spec.format == AgentConfigFormat::Env {
            validate_env_patch_key(&field.path)?;
        }
    }
    for path in &spec.remove_fields {
        validate_agent_field_path(path, "agent remove_fields path")?;
        if spec.format == AgentConfigFormat::Env {
            validate_env_patch_key(path)?;
        }
    }
    Ok(())
}

fn validate_env_patch_key(path: &[String]) -> anyhow::Result<()> {
    ensure!(
        path.len() == 1,
        "env agent file patch keys must have exactly 1 segment"
    );
    let key = &path[0];
    ensure!(
        key != "$lines" && key != "$newline",
        "reserved env key cannot be patched: {key}"
    );
    validate_env_var_name(key, "env config key")
}

pub fn validate_agent_launch_env(env: &BTreeMap<String, String>) -> anyhow::Result<()> {
    ensure!(env.len() <= 32, "too many agent launch_env entries");
    for (name, value) in env {
        validate_env_var_name(name, "agent launch_env")?;
        ensure!(
            !crate::platform::is_forbidden_agent_launch_env(name),
            "forbidden agent launch_env variable: {name}"
        );
        ensure!(
            !value.chars().any(char::is_control),
            "agent launch_env value for {name} contains control characters"
        );
    }
    Ok(())
}

fn validate_agent_capability(
    agent: &AgentTemplateCapability,
    runtime_kind: PluginRuntimeKind,
) -> anyhow::Result<()> {
    validate_plugin_id(&agent.id)?;
    ensure!(
        !crate::gateway_access::agent_id_reserved(&agent.id),
        "plugin agent id `{}` conflicts with a built-in or retired agent",
        agent.id
    );
    ensure!(
        !agent.name.trim().is_empty()
            && agent.name.len() <= MAX_DISPLAY_NAME_LEN
            && !agent.name.chars().any(char::is_control),
        "agent name must be 1..={MAX_DISPLAY_NAME_LEN} printable bytes"
    );
    if runtime_kind == PluginRuntimeKind::Declarative {
        let has_legacy = agent.config_format.is_some()
            && agent.relative_config_path.is_some()
            && !agent.managed_fields.is_empty();
        ensure!(
            !agent.files.is_empty() || has_legacy || !agent.launch_env.is_empty(),
            "declarative agent plugin must define files, legacy config path/format/fields, or launch_env"
        );
    }
    if let Some(path) = agent.relative_config_path.as_deref() {
        validate_relative_plugin_path(path)?;
    }
    ensure!(agent.files.len() <= 16, "too many agent config files");
    for file in &agent.files {
        validate_agent_file_patch(file)?;
    }
    ensure!(
        agent.detect_binaries.len() <= 8,
        "too many agent detect_binaries"
    );
    for binary in &agent.detect_binaries {
        ensure!(
            !binary.is_empty()
                && binary.len() <= 64
                && !binary.contains('/')
                && !binary.contains('\\')
                && !binary.contains("..")
                && !binary
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control()),
            "invalid agent detect_binaries entry: {binary}"
        );
    }
    if let Some(home_bin) = agent.detect_home_bin.as_deref() {
        validate_relative_plugin_path(home_bin)?;
    }
    if let Some(directory) = agent.detect_dir.as_deref() {
        validate_relative_plugin_path(directory)?;
        ensure!(
            !directory
                .split('/')
                .next()
                .is_some_and(is_protected_home_entry),
            "agent detection directory targets a protected path"
        );
    }
    ensure!(agent.free_fields.len() <= 32, "too many agent free_fields");
    for path in &agent.free_fields {
        validate_agent_field_path(path, "agent free_fields path")?;
    }
    validate_agent_launch_env(&agent.launch_env)?;
    validate_agent_metadata(agent)?;
    Ok(())
}

fn validate_agent_metadata(agent: &AgentTemplateCapability) -> anyhow::Result<()> {
    ensure!(
        agent.aliases.len() <= 8 && agent.user_agents.len() <= 8,
        "too many agent aliases or user-agent products"
    );
    let mut aliases = std::collections::BTreeSet::new();
    for alias in &agent.aliases {
        validate_plugin_id(alias)?;
        ensure!(
            alias != &agent.id
                && aliases.insert(alias)
                && !crate::gateway_access::agent_id_reserved(alias),
            "duplicate or reserved agent alias: {alias}"
        );
    }
    for product in &agent.user_agents {
        validate_plugin_id(product)?;
        ensure!(
            !crate::gateway_access::agent_id_reserved(product),
            "agent user-agent product conflicts with a built-in client"
        );
    }
    if let Some(icon) = &agent.icon {
        validate_plugin_id(icon)?;
    }
    if let Some(notice) = &agent.notice {
        ensure!(
            notice.len() <= 512 && !notice.chars().any(char::is_control),
            "invalid agent model notice"
        );
    }
    if let Some(model) = &agent.model {
        validate_relative_plugin_path(&model.file)?;
        validate_agent_field_path(&model.path, "agent model path")?;
        ensure!(
            model.prefix.len() <= 64
                && !model
                    .prefix
                    .chars()
                    .any(|ch| ch.is_control() || ch.is_whitespace()),
            "invalid agent model prefix"
        );
        ensure!(
            agent
                .files
                .iter()
                .filter(|file| file.relative_path == model.file)
                .count()
                == 1
                && agent
                    .files
                    .iter()
                    .any(|file| file.relative_path == model.file
                        && file.fields.iter().any(|field| field.path == model.path)),
            "agent model must name a field in a declared config file"
        );
        ensure!(
            agent.free_fields.contains(&model.path),
            "agent model path must be declared in free_fields"
        );
        if let Some(effort) = &model.effort_path {
            validate_agent_field_path(effort, "agent effort path")?;
            ensure!(
                effort != &model.path
                    && agent.free_fields.contains(effort)
                    && agent
                        .files
                        .iter()
                        .any(|file| file.relative_path == model.file
                            && file.fields.iter().any(|field| field.path == *effort)),
                "agent effort must name another editable field in its model file"
            );
        }
    }
    validate_agent_own_models(&agent.own_models)?;
    if let Some(base) = &agent.base {
        validate_relative_plugin_path(&base.relative_path)?;
        ensure!(
            !base
                .relative_path
                .split('/')
                .next()
                .is_some_and(is_protected_home_entry),
            "base config targets a protected path"
        );
        ensure!(
            !base.fields.is_empty() && base.fields.len() <= 16,
            "agent base must declare 1 to 16 fields"
        );
        let mut keys = std::collections::BTreeSet::new();
        for field in &base.fields {
            validate_plugin_id(&field.key)?;
            validate_agent_field_path(&field.path, "agent base field")?;
            ensure!(
                !agent
                    .files
                    .iter()
                    .any(|file| file.relative_path == base.relative_path
                        && (file
                            .fields
                            .iter()
                            .any(|managed| managed.path.starts_with(&field.path)
                                || field.path.starts_with(&managed.path))
                            || file
                                .remove_fields
                                .iter()
                                .any(|managed| managed.starts_with(&field.path)
                                    || field.path.starts_with(managed)))),
                "agent base projection overlaps a managed field"
            );
            ensure!(
                !field.path.iter().any(|segment| {
                    let key = segment.to_ascii_lowercase();
                    [
                        "key",
                        "token",
                        "secret",
                        "credential",
                        "auth",
                        "password",
                        "cookie",
                        "session",
                    ]
                    .iter()
                    .any(|keyword| key.contains(keyword))
                }),
                "agent base projection targets a sensitive field"
            );
            ensure!(
                keys.insert(&field.key)
                    && !field.values.is_empty()
                    && field.values.len() <= 16
                    && field.values.iter().all(|value| value.is_boolean()
                        || value.is_i64()
                        || value.as_str().is_some_and(
                            |text| text.len() <= 64 && !text.chars().any(char::is_control)
                        )),
                "agent base projection must list public scalar values"
            );
        }
    }
    if let Some(launch) = &agent.launch {
        ensure!(
            !launch
                .model_flag
                .as_ref()
                .is_some_and(|flag| launch.config_args.contains_key(flag)),
            "agent model flag cannot also name a config argument"
        );
        ensure!(
            launch.config_args.len() <= 8 && launch.plain.len() <= 16,
            "too many agent launch arguments"
        );
        for flag in launch.model_flag.iter().chain(launch.config_args.keys()) {
            ensure!(
                flag.starts_with('-')
                    && flag.len() <= 48
                    && flag.bytes().any(|b| b.is_ascii_alphanumeric())
                    && flag
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "invalid agent launch flag: {flag}"
            );
        }
        for path in launch.config_args.values() {
            validate_relative_plugin_path(path)?;
            ensure!(
                agent.files.iter().any(|file| &file.relative_path == path),
                "agent launch path must name a declared config file"
            );
        }
        for token in &launch.plain {
            ensure!(
                !token.is_empty()
                    && token.len() <= 64
                    && token
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
                "invalid agent plain command"
            );
        }
    }
    if let Some(library) = &agent.library {
        for path in library
            .instructions
            .iter()
            .chain(library.mcp.iter())
            .chain(library.skills.iter())
        {
            validate_relative_plugin_path(path)?;
            ensure!(
                !path.split('/').next().is_some_and(is_protected_home_entry),
                "agent library targets a protected path"
            );
        }
        ensure!(
            library.mcp.is_some() == library.mcp_format.is_some(),
            "agent library MCP requires its path and format"
        );
        if let Some(format) = &library.mcp_format {
            ensure!(
                matches!(
                    format.as_str(),
                    "alma"
                        | "antigravity"
                        | "claude"
                        | "cline"
                        | "codex"
                        | "commandcode"
                        | "copilot"
                        | "crush"
                        | "cursor"
                        | "devin"
                        | "freehand"
                        | "gemini"
                        | "goose"
                        | "grok"
                        | "hermes"
                        | "kimi"
                        | "omp"
                        | "opencode"
                        | "zed"
                ),
                "unknown agent library MCP format"
            );
        }
    }
    Ok(())
}

pub(crate) fn validate_agent_own_models(models: &[AgentOwnModel]) -> anyhow::Result<()> {
    ensure!(models.len() <= 128, "too many vendor-native models");
    let mut values = std::collections::BTreeSet::new();
    for model in models {
        ensure!(
            values.insert(&model.value),
            "duplicate vendor-native model identifier"
        );
        for text in std::iter::once(&model.value)
            .chain(std::iter::once(&model.model))
            .chain(model.direct.iter())
        {
            ensure!(
                !text.trim().is_empty() && text.len() <= 256 && !text.chars().any(char::is_control),
                "invalid vendor-native model metadata"
            );
        }
    }
    Ok(())
}

fn validate_agent_field_path(path: &[String], label: &str) -> anyhow::Result<()> {
    ensure!(
        !path.is_empty() && path.len() <= 16,
        "{label} must have 1..=16 segments"
    );
    for segment in path {
        ensure!(!segment.is_empty(), "{label} cannot contain empty segments");
    }
    Ok(())
}

fn validate_env_var_name(name: &str, label: &str) -> anyhow::Result<()> {
    let mut bytes = name.bytes();
    let first = bytes.next().unwrap_or_default();
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && (first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
        "invalid {label} variable name: {name}"
    );
    Ok(())
}

fn validate_plugin_header_name(header: &str, field: &str) -> anyhow::Result<()> {
    ensure!(
        !header.is_empty() && header.len() <= 64,
        "{field} header name must be 1..=64 bytes: {header}"
    );
    ensure!(
        header.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        }),
        "{field} contains invalid HTTP header name: {header}"
    );
    let lower = header.to_ascii_lowercase();
    ensure!(
        !lower.starts_with("proxy-")
            && !matches!(
                lower.as_str(),
                "authorization"
                    | "proxy-authorization"
                    | "host"
                    | "cookie"
                    | "connection"
                    | "content-length"
                    | "keep-alive"
                    | "te"
                    | "trailer"
                    | "transfer-encoding"
                    | "upgrade"
                    | "x-api-key"
                    | "x-goog-api-key"
                    | "x-codex-mixin-client-key"
                    | "comate_custom_header"
            ),
        "{field} cannot override protected header: {header}"
    );
    Ok(())
}

fn default_openai_chat() -> ProviderProtocol {
    ProviderProtocol::OpenAiChat
}

pub(super) fn deserialize_plugin_protocol<'de, D>(
    deserializer: D,
) -> Result<ProviderProtocol, D::Error>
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
