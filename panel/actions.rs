//! Allowlisted panel actions and their CLI argument arrays.
//!
//! Every action maps to a fixed CLI command. User values are validated here
//! (the trust boundary), passed as `--flag=value` so they can never be read as
//! another flag, and secrets travel through the child environment only.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::Deserialize;
use serde_json::Value;

use super::cli::ChildSecret;

const MAX_VALUE_CHARS: usize = 16_384;
const MAX_LIST_ITEMS: usize = 512;
const MAX_BENCHMARK_TIMEOUT_SECONDS: u64 = 3_600;
// The CLI invitation flags allow up to one year and a u16 device count.
const MAX_INVITE_MINUTES: u64 =
    codex_mixin::application::provider::remote::InvitationOptions::MAX_MINUTES as u64;
const MAX_INVITE_DEVICES: u64 = u16::MAX as u64;
const SECRET_ENV_PREFIX: &str = "CODEX_MIXIN_PANEL_SECRET_";
/// Literal values with this prefix would be expanded by the CLI from the
/// panel's own environment, so they are rejected.
const CLI_SECRET_REFERENCE: &str = "@env:";

#[derive(Debug, Deserialize)]
#[serde(tag = "action", content = "params", rename_all = "snake_case")]
pub(super) enum PanelAction {
    ServiceStart,
    ServiceStop,
    ServiceRestart,
    ServiceStopRestoreClients,
    ProviderEnable {
        id: String,
    },
    ProviderDisable {
        id: String,
    },
    ProviderRemove {
        id: String,
    },
    ProviderReorder {
        ids: Vec<String>,
    },
    ProviderTest {
        id: String,
    },
    ProviderDiscover {
        id: String,
    },
    ProviderProbe {
        id: String,
    },
    ProviderSelect {
        id: String,
        #[serde(default)]
        models: Vec<String>,
        #[serde(default)]
        model_order: Option<codex_mixin::provider::ModelOrder>,
        #[serde(default)]
        model_contexts: BTreeMap<String, u64>,
        #[serde(default)]
        clear_model_contexts: Vec<String>,
    },
    ProviderAdd {
        preset: String,
        #[serde(default)]
        options: BTreeMap<String, OptionValue>,
    },
    ProviderUpdate {
        id: String,
        #[serde(default)]
        options: BTreeMap<String, OptionValue>,
    },
    ProviderReauthorize {
        id: String,
    },
    BenchmarkStart {
        timeout_seconds: u64,
        #[serde(default)]
        target_output_tokens: Option<u64>,
        #[serde(default)]
        providers: Vec<String>,
        #[serde(default)]
        models: Vec<String>,
    },
    /// Create or replace a model route (fusion, schedule or failover).
    RouteSet {
        route: Value,
        #[serde(default)]
        replace_model: Option<String>,
    },
    RouteDelete {
        model: String,
    },
    KeyCreate {
        name: String,
        limits: Option<codex_mixin::gateway_access::AccessLimits>,
    },
    KeyRevoke {
        id: String,
    },
    RemoteInvite {
        name: String,
        #[serde(default)]
        community: bool,
        #[serde(default)]
        url: String,
        via: Option<String>,
        expires_in_minutes: Option<u64>,
        max_devices: Option<u64>,
        limits: Option<codex_mixin::gateway_access::AccessLimits>,
    },
    RemoteUnshare,
    RemoteRevoke {
        id: String,
    },
    RouteEnable {
        model: String,
    },
    RouteDisable {
        model: String,
    },
    /// Global context engine settings; the gateway reads them at startup.
    ContextConfigure {
        enabled: bool,
        #[serde(default)]
        growth_threshold_tokens: Option<u64>,
        #[serde(default)]
        max_internal_rounds: Option<usize>,
        #[serde(default)]
        context_window_tokens: Option<String>,
    },
    AgentConnect {
        id: String,
        #[serde(default)]
        mode: Option<AgentConnectMode>,
    },
    AgentDisconnect {
        id: String,
    },
    AgentUpgrade {
        id: String,
    },
    EchEnable,
    EchDisable,
    EchTest,
    Update,
    DoctorFix,
    RefreshCodexCatalog,
    NativePluginInstall {
        source: String,
        #[serde(flatten)]
        approval: PluginApproval,
    },
    NativePluginUpdate {
        id: String,
        #[serde(flatten)]
        approval: PluginApproval,
    },
    NativePluginRemove {
        id: String,
    },
    NativePluginEnable {
        id: String,
    },
    NativePluginDisable {
        id: String,
    },
    NativePluginSync {
        id: String,
    },
    NativePluginConfigSet {
        id: String,
        #[serde(default)]
        values: BTreeMap<String, Value>,
        #[serde(default)]
        secrets: BTreeMap<String, Option<String>>,
    },
    NativePluginAccount {
        id: String,
        purpose: Option<String>,
        #[serde(flatten)]
        operation: NativePluginAccountOperation,
    },
    NativePluginAction {
        id: String,
        action_id: String,
        #[serde(default)]
        params: Option<Value>,
        #[serde(default)]
        confirmed: bool,
    },
    NativePluginProbe {
        id: String,
        provider: String,
        model: String,
    },
    NativePluginMarketUrl {
        url: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(super) enum NativePluginAccountOperation {
    Use {
        name: String,
    },
    Refresh,
    Schedule {
        at: String,
        timezone: String,
    },
    ClearSchedule,
    EnableCheckin,
    DisableCheckin,
    Run {
        action_id: String,
        confirmed: bool,
        confirmation: String,
    },
    InstallVendorCli {
        confirmed: bool,
    },
}

/// Codex-only choice between keeping the official account and custom-only.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum AgentConnectMode {
    OfficialAccount,
    CustomOnly,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum OptionValue {
    Flag(bool),
    Text(String),
    List(Vec<String>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OptionKind {
    /// `--flag=value`.
    Text,
    /// `--flag=@env:NAME`; the value goes to the child environment.
    Secret,
    /// `--flag=true|false`.
    Bool,
    /// `--flag` when true, omitted when false.
    Switch,
    /// Repeated `--flag=value`.
    List,
}

/// Provider fields the web panel may set. Executable paths, header
/// environment mappings and gateway keys stay CLI-only on purpose.
const PROVIDER_ADD_OPTIONS: &[(&str, OptionKind)] = &[
    ("id", OptionKind::Text),
    ("reauthorize", OptionKind::Switch),
    ("device_code", OptionKind::Switch),
    ("oauth_timeout_seconds", OptionKind::Text),
    ("key", OptionKind::Secret),
    ("aws_access_key_id", OptionKind::Secret),
    ("aws_secret_access_key", OptionKind::Secret),
    ("aws_session_token", OptionKind::Secret),
    ("aws_region", OptionKind::Text),
    ("display_name", OptionKind::Text),
    ("base_url", OptionKind::Text),
    ("website_url", OptionKind::Text),
    ("quota_url", OptionKind::Text),
    ("quota_username", OptionKind::Text),
    ("quota_workspace_id", OptionKind::Text),
    ("quota_auth_cookie", OptionKind::Secret),
    ("quota_currency", OptionKind::Text),
    ("quota_parser", OptionKind::Text),
    ("model", OptionKind::List),
    ("baidu_auth_bridge", OptionKind::Text),
    ("baidu_code_report", OptionKind::Bool),
    ("protocol", OptionKind::Text),
    ("api_path", OptionKind::Text),
];

const PROVIDER_UPDATE_OPTIONS: &[(&str, OptionKind)] = &[
    ("key", OptionKind::Secret),
    ("clear_key", OptionKind::Switch),
    ("aws_access_key_id", OptionKind::Secret),
    ("aws_secret_access_key", OptionKind::Secret),
    ("aws_session_token", OptionKind::Secret),
    ("aws_region", OptionKind::Text),
    ("clear_aws_session_token", OptionKind::Switch),
    ("clear_aws_credentials", OptionKind::Switch),
    ("display_name", OptionKind::Text),
    ("base_url", OptionKind::Text),
    ("website_url", OptionKind::Text),
    ("quota_url", OptionKind::Text),
    ("clear_quota", OptionKind::Switch),
    ("quota_username", OptionKind::Text),
    ("quota_workspace_id", OptionKind::Text),
    ("clear_quota_workspace_id", OptionKind::Switch),
    ("quota_auth_cookie", OptionKind::Secret),
    ("clear_quota_auth_cookie", OptionKind::Switch),
    ("quota_currency", OptionKind::Text),
    ("quota_parser", OptionKind::Text),
    ("baidu_auth_bridge", OptionKind::Text),
    ("baidu_code_report", OptionKind::Bool),
    ("auto_review_model", OptionKind::Text),
    ("clear_auto_review_model", OptionKind::Switch),
    ("codex_thread_title_model", OptionKind::Text),
    ("clear_codex_thread_title_model", OptionKind::Switch),
    // Custom providers choose their wire protocol and matching API path.
    ("protocol", OptionKind::Text),
    ("api_path", OptionKind::Text),
];

/// A validated CLI invocation ready to run.
#[derive(Debug, Default, Eq, PartialEq)]
pub(super) struct CliInvocation {
    pub(super) args: Vec<String>,
    pub(super) secrets: Vec<ChildSecret>,
}

impl CliInvocation {
    fn fixed(args: &[&str]) -> Self {
        Self {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            secrets: Vec::new(),
        }
    }

    fn push(&mut self, arg: impl Into<String>) {
        self.args.push(arg.into());
    }

    fn push_value(&mut self, flag: &str, value: &str) -> Result<(), String> {
        validate_value(flag, value)?;
        self.args.push(format!("--{flag}={value}"));
        Ok(())
    }

    fn push_secret(&mut self, flag: &str, value: &str) -> Result<(), String> {
        if value.chars().any(char::is_control) {
            return Err(format!("{flag} contains control characters"));
        }
        let env_name = format!("{SECRET_ENV_PREFIX}{}", self.secrets.len());
        self.args
            .push(format!("--{flag}={CLI_SECRET_REFERENCE}{env_name}"));
        self.secrets.push(ChildSecret {
            env_name,
            value: value.to_owned(),
        });
        Ok(())
    }

    fn push_id(&mut self, label: &str, id: &str) -> Result<(), String> {
        validate_positional(label, id)?;
        self.args.push(id.to_owned());
        Ok(())
    }

    fn push_options(
        &mut self,
        options: &BTreeMap<String, OptionValue>,
        allowed: &[(&str, OptionKind)],
    ) -> Result<(), String> {
        for (name, value) in options {
            let kind = allowed
                .iter()
                .find(|(allowed_name, _)| allowed_name == name)
                .map(|(_, kind)| *kind)
                .ok_or_else(|| format!("unsupported provider option: {name}"))?;
            let flag = name.replace('_', "-");
            match (kind, value) {
                (OptionKind::Text | OptionKind::Secret, OptionValue::Text(text))
                    if text.trim().is_empty() => {}
                (OptionKind::Text, OptionValue::Text(text)) => {
                    self.push_value(&flag, text.trim())?
                }
                (OptionKind::Secret, OptionValue::Text(text)) => {
                    self.push_secret(&flag, text.trim())?;
                }
                (OptionKind::Bool, OptionValue::Flag(enabled)) => {
                    self.push(format!("--{flag}={enabled}"));
                }
                (OptionKind::Switch, OptionValue::Flag(true)) => self.push(format!("--{flag}")),
                (OptionKind::Switch, OptionValue::Flag(false)) => {}
                (OptionKind::List, OptionValue::List(items)) => {
                    ensure_list_size(name, items)?;
                    for item in items {
                        self.push_value(&flag, item.trim())?;
                    }
                }
                _ => return Err(format!("provider option {name} has the wrong type")),
            }
        }
        Ok(())
    }
}

fn validate_value(label: &str, value: &str) -> Result<(), String> {
    if value.chars().count() > MAX_VALUE_CHARS {
        return Err(format!("{label} is too long"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{label} contains control characters"));
    }
    if value.starts_with(CLI_SECRET_REFERENCE) {
        return Err(format!("{label} cannot reference environment variables"));
    }
    Ok(())
}

/// Positional values (provider ids, model names) must not look like flags.
fn route_model_command(command: &'static str, model: &str) -> Result<CliInvocation, String> {
    validate_positional("route model", model)?;
    let mut invocation = CliInvocation::fixed(&["route", command]);
    invocation.push_value("model", model)?;
    Ok(invocation)
}

fn validate_positional(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} is empty"));
    }
    if value.starts_with('-') {
        return Err(format!("{label} cannot start with '-'"));
    }
    validate_value(label, value)
}

fn ensure_list_size(label: &str, items: &[String]) -> Result<(), String> {
    if items.len() > MAX_LIST_ITEMS {
        return Err(format!("{label} has too many entries"));
    }
    Ok(())
}

/// `agent <operation> <id>`; the CLI validates the id against its registry.
fn agent_command(operation: &str, id: &str) -> Result<CliInvocation, String> {
    let mut invocation = CliInvocation::fixed(&["agent", operation]);
    invocation.push_id("agent id", id)?;
    Ok(invocation)
}

fn provider_id_command(operation: &str, id: &str) -> Result<CliInvocation, String> {
    let mut invocation = CliInvocation::fixed(&["providers", operation]);
    invocation.push_id("provider id", id)?;
    Ok(invocation)
}

fn remote_invite_command(
    name: &str,
    community: bool,
    url: &str,
    via: Option<&str>,
    limits: Option<&codex_mixin::gateway_access::AccessLimits>,
) -> Result<CliInvocation, String> {
    if url.contains(['@', '?', '#']) || via.is_some_and(|via| via.contains(['@', '?', '#'])) {
        return Err("gateway URL must not contain credentials, query or fragment".to_owned());
    }
    let mut invocation = if let Some(via) = via {
        if community || !url.is_empty() {
            return Err("choose one sharing destination".to_owned());
        }
        let loopback_preview = url::Url::parse(via).is_ok_and(|url| {
            url.scheme() == "http"
                && url.path() == "/"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && match url.host() {
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    _ => false,
                }
        });
        if via != "local"
            && !loopback_preview
            && !via
                .strip_prefix("lan:")
                .is_some_and(|ip| ip.parse::<IpAddr>().is_ok())
        {
            return Err("choose a LAN IP or local preview".to_owned());
        }
        let mut invocation = CliInvocation::fixed(&["remote", "share", "--json"]);
        invocation.push_value("via", via)?;
        invocation
    } else if community {
        CliInvocation::fixed(&["remote", "share", "--via=community", "--json"])
    } else {
        let mut invocation = CliInvocation::fixed(&["remote", "invite", "--json"]);
        invocation.push_value("url", url.trim())?;
        invocation
    };
    invocation.push_value("name", name.trim())?;
    if let Some(limits) = limits {
        invocation.push_value(
            "limits-json",
            &serde_json::to_string(limits).map_err(|e| e.to_string())?,
        )?;
    }
    Ok(invocation)
}

fn plugin_identifier(
    invocation: &mut CliInvocation,
    flag: &str,
    id: &str,
    punctuation: &[u8],
) -> Result<(), String> {
    validate_positional(flag, id)?;
    if id.len() > 256
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || punctuation.contains(&byte))
    {
        return Err(format!("invalid plugin {flag}"));
    }
    invocation.push_value(flag, id)
}

impl PanelAction {
    /// Whether stdout is a JSON document the panel should parse.
    pub(super) fn prints_json(&self) -> bool {
        matches!(
            self,
            Self::ProviderTest { .. }
                | Self::EchTest
                | Self::KeyCreate { .. }
                | Self::RemoteInvite { .. }
                | Self::NativePluginInstall { .. }
                | Self::NativePluginUpdate { .. }
                | Self::NativePluginRemove { .. }
                | Self::NativePluginEnable { .. }
                | Self::NativePluginDisable { .. }
                | Self::NativePluginSync { .. }
                | Self::NativePluginConfigSet { .. }
                | Self::NativePluginAccount { .. }
                | Self::NativePluginAction { .. }
                | Self::NativePluginProbe { .. }
                | Self::NativePluginMarketUrl { .. }
        )
    }

    /// CLI calls in order; a failure stops the sequence.
    pub(super) fn invocations(&self) -> Result<Vec<CliInvocation>, String> {
        let invocation = self.invocation()?;
        if matches!(
            self,
            Self::RouteSet { .. }
                | Self::RouteDelete { .. }
                | Self::RouteEnable { .. }
                | Self::RouteDisable { .. }
        ) {
            // Route changes reach clients and the gateway only after apply.
            return Ok(vec![invocation, CliInvocation::fixed(&["config", "apply"])]);
        }
        Ok(vec![invocation])
    }

    pub(super) fn invocation(&self) -> Result<CliInvocation, String> {
        match self {
            Self::ServiceStart => Ok(CliInvocation::fixed(&["service", "start"])),
            Self::ServiceStop => Ok(CliInvocation::fixed(&["service", "stop"])),
            Self::ServiceRestart => Ok(CliInvocation::fixed(&["service", "restart"])),
            Self::ServiceStopRestoreClients => Ok(CliInvocation::fixed(&[
                "service",
                "stop",
                "--restore-clients",
            ])),
            Self::ProviderEnable { id } => provider_id_command("enable", id),
            Self::ProviderDisable { id } => provider_id_command("disable", id),
            Self::ProviderRemove { id } => provider_id_command("remove", id),
            Self::ProviderDiscover { id } => provider_id_command("discover", id),
            Self::ProviderProbe { id } => provider_id_command("probe", id),
            Self::ProviderTest { id } => {
                let mut invocation = provider_id_command("test", id)?;
                invocation.push("--json");
                Ok(invocation)
            }
            Self::ProviderReorder { ids } => {
                if ids.is_empty() {
                    return Err("provider order is empty".to_owned());
                }
                ensure_list_size("provider order", ids)?;
                let mut invocation = CliInvocation::fixed(&["providers", "reorder"]);
                for id in ids {
                    invocation.push_id("provider id", id)?;
                }
                Ok(invocation)
            }
            Self::ProviderSelect {
                id,
                models,
                model_order,
                model_contexts,
                clear_model_contexts,
            } => {
                let mut invocation = provider_id_command("select", id)?;
                if let Some(order) = model_order {
                    invocation.push_value("model-order", order.as_str())?;
                }
                ensure_list_size("models", models)?;
                ensure_list_size("clear model contexts", clear_model_contexts)?;
                for model in models {
                    validate_positional("model", model)?;
                    invocation.push_value("model", model)?;
                }
                for (model, tokens) in model_contexts {
                    validate_positional("model", model)?;
                    invocation.push_value("model-context", &format!("{model}={tokens}"))?;
                }
                for model in clear_model_contexts {
                    validate_positional("model", model)?;
                    invocation.push_value("clear-model-context", model)?;
                }
                Ok(invocation)
            }
            Self::ProviderAdd { preset, options } => {
                let mut invocation = CliInvocation::fixed(&["providers", "add"]);
                validate_positional("preset", preset)?;
                invocation.push_value("preset", preset)?;
                invocation.push_options(options, PROVIDER_ADD_OPTIONS)?;
                Ok(invocation)
            }
            Self::ProviderUpdate { id, options } => {
                let mut invocation = provider_id_command("update", id)?;
                invocation.push_options(options, PROVIDER_UPDATE_OPTIONS)?;
                Ok(invocation)
            }
            Self::ProviderReauthorize { id } => provider_id_command("reauthorize", id),
            Self::BenchmarkStart {
                timeout_seconds,
                target_output_tokens,
                providers,
                models,
            } => {
                if !(1..=MAX_BENCHMARK_TIMEOUT_SECONDS).contains(timeout_seconds) {
                    return Err(format!(
                        "timeout must be between 1 and {MAX_BENCHMARK_TIMEOUT_SECONDS} seconds"
                    ));
                }
                let mut invocation = CliInvocation::fixed(&["benchmark", "start"]);
                invocation.push(format!("--timeout-seconds={timeout_seconds}"));
                if let Some(tokens) = target_output_tokens {
                    invocation.push(format!("--target-output-tokens={tokens}"));
                }
                ensure_list_size("providers", providers)?;
                ensure_list_size("models", models)?;
                for provider in providers {
                    validate_positional("provider id", provider)?;
                    invocation.push_value("provider", provider)?;
                }
                for model in models {
                    validate_positional("model", model)?;
                    invocation.push_value("model", model)?;
                }
                Ok(invocation)
            }
            Self::RouteSet {
                route,
                replace_model,
            } => {
                if !route.is_object() {
                    return Err("model route must be a JSON object".to_owned());
                }
                let mut invocation = CliInvocation::fixed(&["route", "set"]);
                invocation.push_value("route-json", &route.to_string())?;
                if let Some(model) = replace_model {
                    validate_positional("route model", model)?;
                    invocation.push_value("replace-model", model)?;
                }
                Ok(invocation)
            }
            Self::ContextConfigure {
                enabled,
                growth_threshold_tokens,
                max_internal_rounds,
                context_window_tokens,
            } => {
                let mut invocation = CliInvocation::fixed(&["context", "config", "set"]);
                invocation.push(format!("--enabled={enabled}"));
                if let Some(tokens) = growth_threshold_tokens {
                    if *tokens == 0 {
                        return Err("growth threshold tokens must be positive".to_owned());
                    }
                    invocation.push(format!("--growth-threshold-tokens={tokens}"));
                }
                if let Some(rounds) = max_internal_rounds {
                    if !(1..=10).contains(rounds) {
                        return Err("max internal rounds must be between 1 and 10".to_owned());
                    }
                    invocation.push(format!("--max-internal-rounds={rounds}"));
                }
                if let Some(window) = context_window_tokens {
                    let window = window.trim();
                    if !window.is_empty() {
                        invocation.push_value("context-window-tokens", window)?;
                    }
                }
                invocation.push("--json");
                Ok(invocation)
            }
            Self::RouteDelete { model } => route_model_command("delete", model),
            Self::KeyCreate { name, limits } => {
                let mut invocation = CliInvocation::fixed(&["config", "keys", "create"]);
                invocation.push_value("name", name.trim())?;
                if let Some(limits) = limits {
                    invocation.push_value(
                        "limits-json",
                        &serde_json::to_string(limits).map_err(|e| e.to_string())?,
                    )?;
                }
                invocation.push("--json");
                Ok(invocation)
            }
            Self::KeyRevoke { id } => {
                let mut invocation = CliInvocation::fixed(&["config", "keys", "revoke"]);
                invocation.push_id("key id", id)?;
                invocation.push("--json");
                Ok(invocation)
            }
            Self::RemoteUnshare => Ok(CliInvocation::fixed(&["remote", "unshare", "--json"])),
            Self::RemoteInvite {
                name,
                url,
                via,
                expires_in_minutes,
                max_devices,
                limits,
                community,
            } => {
                let mut invocation =
                    remote_invite_command(name, *community, url, via.as_deref(), limits.as_ref())?;
                for (flag, value, max) in [
                    ("expires-in-minutes", expires_in_minutes, MAX_INVITE_MINUTES),
                    ("max-devices", max_devices, MAX_INVITE_DEVICES),
                ] {
                    if let Some(value) = value {
                        if !(1..=max).contains(value) {
                            return Err(format!("{flag} must be between 1 and {max}"));
                        }
                        invocation.push_value(flag, &value.to_string())?;
                    }
                }
                Ok(invocation)
            }
            Self::RemoteRevoke { id } => {
                let mut invocation = CliInvocation::fixed(&["remote", "revoke"]);
                invocation.push_id("device id", id)?;
                Ok(invocation)
            }
            Self::RouteEnable { model } => route_model_command("enable", model),
            Self::RouteDisable { model } => route_model_command("disable", model),
            Self::AgentConnect { id, mode } => {
                let mut invocation = agent_command("connect", id)?;
                match mode {
                    Some(AgentConnectMode::OfficialAccount) => {
                        invocation.push("--mode=official-account")
                    }
                    Some(AgentConnectMode::CustomOnly) => invocation.push("--mode=custom-only"),
                    None => {}
                }
                Ok(invocation)
            }
            Self::AgentDisconnect { id } => agent_command("disconnect", id),
            Self::AgentUpgrade { id } => agent_command("upgrade", id),
            Self::EchEnable => Ok(CliInvocation::fixed(&["ech", "enable"])),
            Self::EchDisable => Ok(CliInvocation::fixed(&["ech", "disable"])),
            Self::EchTest => Ok(CliInvocation::fixed(&["ech", "test", "--json"])),
            Self::Update => Ok(CliInvocation::fixed(&["update"])),
            Self::DoctorFix => Ok(CliInvocation::fixed(&["doctor", "--fix", "--quick"])),
            Self::RefreshCodexCatalog => Ok(CliInvocation::fixed(&["refresh-codex-catalog"])),
            Self::NativePluginInstall { source, approval } => {
                let mut invocation = CliInvocation::fixed(&["plugin", "install", "--json"]);
                invocation.push_value("source", native_plugin_source(source)?)?;
                approval.apply(&mut invocation)?;
                Ok(invocation)
            }
            Self::NativePluginUpdate { id, approval } => {
                let mut invocation = native_plugin_id_command("update", id)?;
                approval.apply(&mut invocation)?;
                Ok(invocation)
            }
            Self::NativePluginRemove { id } => native_plugin_id_command("remove", id),
            Self::NativePluginEnable { id } => native_plugin_id_command("enable", id),
            Self::NativePluginDisable { id } => native_plugin_id_command("disable", id),
            Self::NativePluginSync { id } => native_plugin_id_command("sync", id),
            Self::NativePluginConfigSet {
                id,
                values,
                secrets,
            } => native_plugin_config_set_command(id, values, secrets),
            Self::NativePluginAccount {
                id,
                purpose,
                operation,
            } => native_plugin_account_command(id, purpose.as_deref(), operation),
            Self::NativePluginAction {
                id,
                action_id,
                params,
                confirmed,
            } => native_plugin_action_command(id, action_id, params.as_ref(), *confirmed),
            Self::NativePluginProbe {
                id,
                provider,
                model,
            } => native_plugin_probe_command(id, provider, model),
            Self::NativePluginMarketUrl { url } => {
                validate_value("market url", url)?;
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err("market URL must use http or https".to_owned());
                }
                let mut invocation = CliInvocation::fixed(&["plugin", "market-url", "--json"]);
                invocation.push(url.trim());
                Ok(invocation)
            }
        }
    }
}

fn native_plugin_id_command(operation: &str, id: &str) -> Result<CliInvocation, String> {
    let mut invocation = CliInvocation::fixed(&["plugin", operation, "--json"]);
    plugin_identifier(&mut invocation, "id", id, b"-_")?;
    Ok(invocation)
}

pub(super) fn native_plugin_source(source: &str) -> Result<&str, String> {
    let trimmed = source.trim();
    validate_value("plugin source", trimmed)?;
    let is_id = !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        });
    let is_http = trimmed.starts_with("http://") || trimmed.starts_with("https://");
    if !is_id && !is_http {
        return Err(
            "web panel only installs plugins by market ID or http(s) bundle URL".to_owned(),
        );
    }
    Ok(trimmed)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct PluginApproval {
    approve_plan: Option<String>,
    grant_scope: Vec<String>,
    grant: Vec<String>,
    grant_origin: Vec<String>,
    grant_auth_origin: Vec<String>,
    grant_credential: Vec<String>,
}

impl PluginApproval {
    fn apply(&self, invocation: &mut CliInvocation) -> Result<(), String> {
        if let Some(digest) = &self.approve_plan {
            invocation.push_value("approve-plan", digest)?;
        }
        for (flag, values) in [
            ("grant-scope", &self.grant_scope),
            ("grant", &self.grant),
            ("grant-origin", &self.grant_origin),
            ("grant-auth-origin", &self.grant_auth_origin),
            ("grant-credential", &self.grant_credential),
        ] {
            for value in values {
                invocation.push_value(flag, value)?;
            }
        }
        Ok(())
    }
}

fn native_plugin_account_command(
    id: &str,
    purpose: Option<&str>,
    operation: &NativePluginAccountOperation,
) -> Result<CliInvocation, String> {
    let mut invocation = CliInvocation::fixed(&["plugin", "account", "--json"]);
    plugin_identifier(&mut invocation, "id", id, b"-_")?;
    if let Some(purpose) = purpose {
        plugin_identifier(&mut invocation, "purpose", purpose, b"-_")?;
    }
    match operation {
        NativePluginAccountOperation::Use { name } => {
            validate_positional("account name", name)?;
            invocation.push("use");
            invocation.push(name);
        }
        NativePluginAccountOperation::Refresh => invocation.push("refresh"),
        NativePluginAccountOperation::Schedule { at, timezone } => {
            invocation.push("checkin");
            invocation.push("schedule");
            invocation.push_value("at", at)?;
            invocation.push_value("timezone", timezone)?;
        }
        NativePluginAccountOperation::ClearSchedule => {
            invocation.push("checkin");
            invocation.push("clear-schedule");
        }
        NativePluginAccountOperation::EnableCheckin => {
            invocation.push("checkin");
            invocation.push("enable");
        }
        NativePluginAccountOperation::DisableCheckin => {
            invocation.push("checkin");
            invocation.push("disable");
        }
        NativePluginAccountOperation::Run {
            action_id,
            confirmed,
            confirmation,
        } => {
            validate_positional("account action", action_id)?;
            if !confirmed {
                return Err("account action requires confirmation".to_owned());
            }
            invocation.push("action");
            invocation.push(action_id);
            invocation.push("--confirm");
            if confirmation.len() != 64
                || !confirmation.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err("invalid account action confirmation".to_owned());
            }
            invocation.push_value("confirmation", confirmation)?;
        }
        NativePluginAccountOperation::InstallVendorCli { confirmed } => {
            if !confirmed {
                return Err("vendor CLI installation requires confirmation".to_owned());
            }
            invocation.push("vendor-cli");
            invocation.push("install");
            invocation.push("--confirm");
        }
    }
    Ok(invocation)
}

fn native_plugin_config_set_command(
    id: &str,
    values: &BTreeMap<String, Value>,
    secrets: &BTreeMap<String, Option<String>>,
) -> Result<CliInvocation, String> {
    let mut invocation = CliInvocation::fixed(&["plugin", "config", "set", "--json"]);
    plugin_identifier(&mut invocation, "id", id, b"-_")?;
    if !values.is_empty() {
        let json_str = serde_json::to_string(values)
            .map_err(|_| "failed to serialize plugin settings".to_owned())?;
        invocation.push_value("values-json", &json_str)?;
    }
    if !secrets.is_empty() {
        let json_str = serde_json::to_string(secrets)
            .map_err(|_| "failed to serialize plugin secrets".to_owned())?;
        invocation.push_secret("secrets-json", &json_str)?;
    }
    Ok(invocation)
}

fn native_plugin_action_command(
    id: &str,
    action_id: &str,
    params: Option<&Value>,
    confirmed: bool,
) -> Result<CliInvocation, String> {
    let mut invocation = CliInvocation::fixed(&["plugin", "action", "--json"]);
    plugin_identifier(&mut invocation, "id", id, b"-_")?;
    plugin_identifier(&mut invocation, "action", action_id, b"-_.")?;
    if confirmed {
        invocation.push("--confirm");
    }
    if let Some(params) = params {
        let json_str = serde_json::to_string(params)
            .map_err(|_| "failed to serialize plugin action params".to_owned())?;
        invocation.push_value("params-json", &json_str)?;
    }
    Ok(invocation)
}

fn native_plugin_probe_command(
    id: &str,
    provider: &str,
    model: &str,
) -> Result<CliInvocation, String> {
    let mut invocation = CliInvocation::fixed(&["plugin", "probe", "--json"]);
    plugin_identifier(&mut invocation, "id", id, b"-_")?;
    plugin_identifier(&mut invocation, "provider", provider, b"-_.")?;
    validate_positional("model", model)?;
    invocation.push_value("model", model)?;
    Ok(invocation)
}
