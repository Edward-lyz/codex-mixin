//! Plugin wire versions and capability negotiation are independent of the package version.
use super::{PluginManifest, PluginRuntimeKind, SecretAccess, SettingFieldKind};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const SUPPORTED: &[&str] = &[
    "extensions.plan@1",
    "request.policy@1",
    "stream.policy@1",
    "observe.attempt@1",
    "observe.turn@1",
    "observe.reported_model@1",
    "metrics.own@1",
    "state.own@1",
    "health.suggest@1",
    "operation.bind@1",
    "route.hint@1",
    "context.hint@1",
    "task.interval@1",
    "service.read@1",
    "ui.target@1",
    "agent.patches@1",
    "agent.own@1",
    "agent.base@1",
    "privacy.detect@1",
    "probe.active@1",
    "auth.browser@1",
    "auth.refresh@1",
    "declarative.rules@1",
    "observer.health@1",
    "provider.http@1",
    "provider.fetch@1",
    "provider.selected_credential@1",
    "provider.account_pool@1",
    "provider.wire_policy@1",
    "gateway.on_request@1",
    "gateway.on_attempt@1",
    "gateway.on_begin@1",
    "gateway.model_map@1",
    "gateway.request_options@1",
    "gateway.on_finish@1",
    "gateway.on_event@1",
    "gateway.on_response@1",
    "gateway.on_route@1",
    "gateway.on_account@1",
    "gateway.on_provider@1",
    "gateway.on_headers@1",
    "gateway.on_usage@1",
    "gateway.on_sign_in@1",
    "auth.checkin@1",
    "auth.calls@1",
    "auth.actions@1",
    "auth.vendor_cli@1",
    "auth.interactive@1",
    "auth.import@1",
    "tool.list@1",
    "tool.call@1",
    "search.list@1",
    "search.query@1",
    "search.read@1",
    "host.read.providers_list@1",
    "host.read.usage_day@1",
    "ui.action@1",
    "ui.view@1",
    "ui.page@1",
    "ui.page.options@1",
    "ui.page.replace@1",
    "ui.page.service@1",
    "host.log@1",
    "host.toast@1",
    "host.credentials.status@1",
    "host.read.usage_summary@1",
    "host.models.load@1",
    "host.models.tag@1",
    "host.usage.report@1",
    "host.reports.accounts@1",
    "host.auth.lock@1",
    "host.auth.set@1",
    "host.auth.remove@1",
];
// API 1.1 callbacks required whenever their associated grant is accepted.
// Shared grants may cover several mandatory methods. Conditional hooks (quota,
// migration, UI slots and subscriptions) are selected by Activation::accept.
pub(crate) fn direct_callbacks() -> impl Iterator<Item = (&'static str, &'static str)> {
    SUPPORTED
        .iter()
        .copied()
        .filter_map(|cap| {
            let name = cap.strip_suffix("@1")?;
            // Only on_* grants install handlers. Model and parameter
            // modifiers are checked on existing callback results.
            (name.starts_with("gateway.on_")
                || name.starts_with("tool.")
                || name.starts_with("search.")
                || matches!(
                    name,
                    "auth.checkin" | "auth.calls" | "auth.import" | "agent.own" | "privacy.detect"
                ))
            .then_some((name, cap))
        })
        .chain(
            [
                "auth.prompt",
                "auth.validate",
                "auth.authorize",
                "auth.callback",
                "auth.cancel_authorization",
            ]
            .into_iter()
            .map(|method| (method, "auth.interactive@1")),
        )
        .chain([
            ("page.service", "ui.page.service@1"),
            ("auth.actions", "auth.actions@1"),
            ("auth.action", "auth.actions@1"),
            ("auth.cli_installed", "auth.vendor_cli@1"),
            ("auth.cli_install", "auth.vendor_cli@1"),
        ])
}
/// Activation-scoped reporting capabilities available only to API 1.1 Node provider plugins.
pub const REPORT_CAPABILITIES: [&str; 3] = [
    "host.models.load@1",
    "host.models.tag@1",
    "host.usage.report@1",
];
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Api {
    pub major: u32,
    pub minor: u32,
}
pub const CURRENT: Api = Api { major: 1, minor: 0 };
/// Plugin API 1.1 adds the implementation declaration to the handshake.
pub const API_1_1: Api = Api { major: 1, minor: 1 };
pub const SUPPORTED_APIS: &[Api] = &[CURRENT, API_1_1];
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ApiRange {
    pub major: u32,
    pub min_minor: u32,
    pub max_minor: u32,
}
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Activation {
    pub api: Api,
    pub offered: BTreeSet<String>,
    pub accepted: BTreeSet<String>,
    pub upstream_origins: BTreeSet<String>,
    #[serde(default)]
    pub auth_origins: BTreeSet<String>,
    #[serde(default)]
    pub credentials: BTreeMap<String, BTreeSet<String>>,
    pub install_revision: String,
    pub grant_revision: String,
}
#[derive(Deserialize)]
pub struct HandshakeReply {
    pub api: Api,
    pub accepted: BTreeSet<String>,
    #[serde(default)]
    pub implemented_methods: BTreeSet<String>,
    #[serde(default)]
    pub implemented_actions: BTreeSet<String>,
}

/// Host-provided services advertised in the 1.1 handshake: only methods implemented by this
/// build whose capability is in the offered set, in stable order.
pub fn host_methods(offered: &BTreeSet<String>) -> Vec<&'static str> {
    let mut methods = Vec::new();
    if offered.contains("host.auth.lock@1") {
        methods.push("host.auth.lock");
        methods.push("host.auth.unlock");
    }
    if offered.contains("host.auth.remove@1") {
        methods.push("host.auth.remove");
    }
    if offered.contains("host.auth.set@1") {
        methods.push("host.auth.set");
    }
    if offered.contains("host.credentials.status@1") {
        methods.push("host.credentials.status");
    }
    if offered.contains("host.log@1") {
        methods.push("host.log");
    }
    if offered.contains("host.models.load@1") {
        methods.push("host.models.load");
    }
    if offered.contains("host.models.tag@1") {
        methods.push("host.models.tag");
    }
    if offered.contains("host.read.usage_summary@1") {
        methods.push("host.read");
    }
    if offered.contains("host.toast@1") {
        methods.push("host.toast");
    }
    if offered.contains("host.usage.report@1") {
        methods.push("host.usage.report");
    }
    methods
}

/// Report method to capability mapping. Reporting methods are only valid under an activation.
pub fn report_capability(method: &str) -> Option<&'static str> {
    match method {
        "host.models.load" => Some("host.models.load@1"),
        "host.models.tag" => Some("host.models.tag@1"),
        "host.usage.report" => Some("host.usage.report@1"),
        _ => None,
    }
}

/// Host-side callback authorization table. No SDK or plugin manifest can
/// advertise a method that the dispatcher cannot authorize.
pub(crate) fn callbacks() -> impl Iterator<Item = (&'static str, &'static str)> {
    direct_callbacks().chain([
        ("provider.fetch", "provider.fetch@1"),
        ("provider.fetch_read", "provider.fetch@1"),
        ("provider.prepare_request", "provider.http@1"),
        ("provider.list_models", "provider.http@1"),
        ("provider.fetch_quota", "provider.http@1"),
        ("auth.begin", "auth.browser@1"),
        ("auth.complete", "auth.browser@1"),
        ("auth.refresh", "auth.refresh@1"),
        ("agent.render_patches", "agent.patches@1"),
        ("probe.plan", "probe.active@1"),
        ("probe.analyze", "probe.active@1"),
        ("ui.render", "ui.view@1"),
        ("action.run", "ui.action@1"),
        ("observer.on_turn_finished", "observer.health@1"),
        ("extension.attempt", "observe.attempt@1"),
        ("extension.turn", "observe.turn@1"),
        ("extension.tick", "task.interval@1"),
    ])
}

pub fn diagnostics() -> serde_json::Value {
    // Migration runs only during preflight, never as an ordinary RPC.
    let callbacks = callbacks()
        .chain([("extension.migrate", "state.own@1")])
        .collect::<BTreeMap<_, _>>();
    serde_json::json!({"manifest_schemas":[1,2],"experimental_schema":1,"stable_api":CURRENT,"plugin_apis":SUPPORTED_APIS,
        "implemented_capabilities":SUPPORTED,"callback_methods":callbacks,"host_methods":host_methods(&SUPPORTED.iter().map(ToString::to_string).collect()),"active_ui_slots":["plugin_detail","quota_wall","dashboard_card","provider_badge","model_row"],"runtimes":["declarative","node_stdio"],"reverse_rpc":true})
}
fn valid_cap(c: &str) -> bool {
    c.rsplit_once('@').is_some_and(|(name, version)| {
        !name.is_empty()
            && name.len() < 80
            && name.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            })
            && version
                .parse::<u32>()
                .is_ok_and(|v| v > 0 && v.to_string() == version)
    })
}
/// Origin equality includes scheme and effective port. A grant is not a URL prefix.
pub fn origin(raw: &str, declaration: bool) -> anyhow::Result<String> {
    let url = url::Url::parse(raw).context("invalid plugin URL")?;
    ensure!(
        matches!(url.scheme(), "https" | "http")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "invalid plugin origin"
    );
    if declaration {
        ensure!(
            url.path() == "/" && url.query().is_none(),
            "permission must name an origin, not a path or query"
        );
    }
    Ok(url.origin().ascii_serialization())
}
// A regional credential purpose is not an arbitrary format string. At most one
// selector is allowed and all choices must resolve to declared secret fields.
fn credential_candidates(
    m: &PluginManifest,
    purpose: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let parts = purpose.split_once('{');
    let candidates = if let Some((prefix, rest)) = parts {
        let (selector, suffix) = rest
            .split_once('}')
            .context("invalid credential selector")?;
        let field = m
            .settings_schema
            .iter()
            .find(|f| f.key == selector && f.kind == SettingFieldKind::Select)
            .context("credential selector requires a declared select setting")?;
        ensure!(!field.options.is_empty(), "empty credential selector");
        field
            .options
            .iter()
            .map(|opt| (opt.value.clone(), format!("{prefix}{}{suffix}", opt.value)))
            .collect()
    } else {
        vec![(String::new(), purpose.to_owned())]
    };
    ensure!(
        candidates.iter().all(|(_, key)| m
            .settings_schema
            .iter()
            .any(|f| f.kind == SettingFieldKind::Secret && f.key == *key)),
        "credential scope must name declared secret settings"
    );
    Ok(candidates)
}
pub fn credential_key(
    m: &PluginManifest,
    purpose: &str,
    settings: &BTreeMap<String, Value>,
) -> anyhow::Result<String> {
    let options = credential_candidates(m, purpose)?;
    if let Some((_, rest)) = purpose.split_once('{') {
        let name = rest
            .split_once('}')
            .context("invalid credential selector")?
            .0;
        let selected = settings
            .get(name)
            .and_then(Value::as_str)
            .context("missing credential selection")?;
        return options
            .into_iter()
            .find(|(value, _)| value == selected)
            .map(|(_, key)| key)
            .context("unknown credential selection");
    }
    Ok(purpose.to_owned())
}
pub fn validate(m: &PluginManifest) -> anyhow::Result<()> {
    let api = m.plugin_api.as_ref().context("v2 requires plugin_api")?;
    ensure!(
        api.min_minor <= api.max_minor,
        "invalid plugin_api minor range"
    );
    semver::Version::parse(&m.version).context("v2 package version must be SemVer")?;
    let mut seen = BTreeSet::new();
    ensure!(
        m.requires.len() + m.optional.len() <= 64,
        "too many plugin capabilities"
    );
    for c in m.requires.iter().chain(&m.optional) {
        ensure!(
            valid_cap(c) && seen.insert(c),
            "invalid or duplicate capability: {c}"
        );
    }
    let required = |cap: &str| m.requires.iter().any(|s| s == cap);
    super::extensions::validate(m)?;
    if let Some(provider) = &m.capabilities.provider {
        ensure!(
            m.runtime.kind == PluginRuntimeKind::NodeStdio && required("provider.http@1"),
            "provider registration requires provider.http@1"
        );
        if required("provider.fetch@1") {
            ensure!(
                !provider.fast_path_http && m.permissions.read_body && m.permissions.mutate_body,
                "provider.fetch requires fast_path_http=false and explicit body permissions"
            );
        }
        if let Some(key) = &provider.credential_purpose {
            credential_candidates(m, key)?;
            ensure!(
                m.permissions
                    .credentials
                    .get("auth.refresh")
                    .is_some_and(|keys| keys.contains(key)),
                "provider credential_purpose must be declared for auth.refresh"
            );
        }
        let default = origin(&provider.base_url, false)?;
        ensure!(
            m.permissions
                .upstream_origins
                .iter()
                .any(|s| origin(s, true).ok().as_ref() == Some(&default)),
            "provider base_url must be declared in upstream_origins"
        );
    }
    if let Some(d) = &m.declarative {
        ensure!(
            (m.runtime.kind == PluginRuntimeKind::Declarative || !m.extensions.is_empty())
                && required("declarative.rules@1"),
            "declarative rules require declarative.rules@1"
        );
        for (control, setting) in &d.setting_bindings {
            let kind = match control.as_str() {
                "reversible" | "strip_think_tags" | "guard_empty_reply" => {
                    SettingFieldKind::Boolean
                }
                "providers_include" | "providers_exclude" => SettingFieldKind::StringList,
                "custom_patterns" if !m.extensions.is_empty() => SettingFieldKind::StringList,
                "auto_degrade" if d.health_observer.is_some() => SettingFieldKind::Boolean,
                "failure_threshold" | "slow_ttft_ms" if d.health_observer.is_some() => {
                    SettingFieldKind::Number
                }
                name if name
                    .strip_prefix("rule_")
                    .is_some_and(|id| d.redaction_rules.iter().any(|rule| rule.id == id)) =>
                {
                    SettingFieldKind::Boolean
                }
                _ => anyhow::bail!("unknown declarative setting binding: {control}"),
            };
            ensure!(
                m.settings_schema
                    .iter()
                    .any(|f| &f.key == setting && f.kind == kind),
                "undeclared or incompatible rule setting: {setting}"
            );
        }
        for rule in &d.param_overrides {
            for pattern in [&rule.model_pattern, &rule.provider_pattern]
                .into_iter()
                .flatten()
            {
                regex::Regex::new(pattern).context("invalid v2 override pattern")?;
            }
        }
        ensure!(
            d.health_observer.is_none()
                || (!m.extensions.is_empty()
                    && required("health.suggest@1")
                    && required("observe.attempt@1")),
            "declarative health requires an authorized attempt observer and health suggestions"
        );
        if !d.redaction_rules.is_empty()
            || !d.param_overrides.is_empty()
            || d.stream_filter.is_some()
        {
            ensure!(
                m.permissions.read_body && m.permissions.mutate_body,
                "body rules must declare read_body and mutate_body"
            );
        }
    }
    if m.capabilities.agent.is_some() {
        ensure!(
            required("agent.patches@1"),
            "agent registration requires agent.patches@1"
        );
    }
    if m.capabilities.probe.as_ref().is_some_and(|p| p.enabled) {
        ensure!(
            required("probe.active@1"),
            "probe registration requires probe.active@1"
        );
    }
    if m.requires
        .iter()
        .chain(&m.optional)
        .any(|cap| cap == "gateway.on_request@1")
    {
        ensure!(
            m.runtime.kind == PluginRuntimeKind::NodeStdio
                && m.capabilities
                    .hooks
                    .contains(&super::HookStage::BeforeRequest)
                && m.permissions.read_body
                && m.permissions.mutate_body,
            "gateway.on_request@1 requires a node_stdio before_request hook with read_body and mutate_body"
        );
    }
    let declares_page = m
        .requires
        .iter()
        .chain(&m.optional)
        .any(|cap| matches!(cap.as_str(), "ui.page@1" | "ui.page.options@1"));
    let has_window_part = m.ui.page.is_some() || !m.ui.panels.is_empty();
    ensure!(
        has_window_part || !declares_page,
        "ui.page@1 and ui.page.options@1 require a declared ui.page"
    );
    if has_window_part {
        ensure!(required("ui.page@1"), "ui.page requires ui.page@1");
    }
    ensure!(
        !m.requires
            .iter()
            .chain(&m.optional)
            .any(|cap| cap == "ui.page.replace@1")
            || m.ui
                .page
                .as_ref()
                .is_some_and(|page| page.replaces.is_some()),
        "ui.page.replace@1 requires a declared replacement"
    );
    ensure!(
        !m.requires
            .iter()
            .chain(&m.optional)
            .any(|cap| cap == "ui.page.service@1")
            || m.ui
                .page
                .as_ref()
                .is_some_and(|page| page.service.is_some()),
        "ui.page.service@1 requires a declared page service"
    );
    if m.capabilities.provider.is_some() {
        ensure!(
            !required("ui.page.options@1"),
            "provider plugins cannot require ui.page.options@1; change provider settings through host config"
        );
    }
    validate_permissions(m)
}

fn validate_permissions(m: &PluginManifest) -> anyhow::Result<()> {
    ensure!(
        m.permissions.upstream_origins.len() <= 64,
        "too many plugin origins"
    );
    for s in &m.permissions.upstream_origins {
        let origin = origin(s, true)?;
        let url = url::Url::parse(&origin)?;
        ensure!(
            url.scheme() == "https"
                || matches!(url.host(),Some(url::Host::Ipv4(ip)) if ip.is_loopback())
                || matches!(url.host(),Some(url::Host::Ipv6(ip)) if ip.is_loopback())
                || url.host_str() == Some("localhost"),
            "provider origins require HTTPS except loopback"
        );
    }
    ensure!(
        m.permissions.auth_origins.len() <= 64,
        "too many auth origins"
    );
    for s in &m.permissions.auth_origins {
        ensure!(
            origin(s, true)?.starts_with("https://"),
            "browser auth requires HTTPS"
        );
    }
    // A purpose names one declared secret setting. The host binds an operation to that key;
    // a plugin response cannot select a different credential.
    for action in &m.ui.actions {
        if let Some(schema) = &action.input_schema {
            schema.validate()?;
        }
        if let Some(binding) = auth_binding(action)? {
            let (cap, purpose) = match &binding {
                AuthBinding::AuthBrowser { purpose, .. } => ("auth.browser@1", Some(purpose)),
                AuthBinding::AuthRefresh { purpose } => ("auth.refresh@1", Some(purpose)),
                AuthBinding::SyncModels => ("provider.http@1", None),
            };
            ensure!(
                m.requires.iter().chain(&m.optional).any(|c| c == cap),
                "action references undeclared capability"
            );
            if let Some(key) = purpose {
                credential_candidates(m, key)?;
            }
        }
    }
    for (method, keys) in &m.permissions.credentials {
        let capability = CREDENTIAL_METHODS
            .iter()
            .find_map(|&(cap, name)| (method == name).then_some(cap));
        ensure!(
            (capability.is_some()
                || matches!(
                    method.as_str(),
                    "provider.prepare_request"
                        | "provider.fetch_quota"
                        | "provider.list_models"
                        | "search.query"
                        | "search.read"
                        | "provider.fetch"
                )
                || method.strip_prefix("action.run/").is_some_and(|id| m
                    .ui
                    .actions
                    .iter()
                    .any(|action| action.id == id && action.binding.is_none())))
                && m.permissions.secrets == SecretAccess::OwnNamespace
                && keys.iter().all(|key| credential_candidates(m, key).is_ok()),
            "v2 credentials must be declared secret settings scoped to a provider method"
        );
        // An empty list makes the capability unavailable. Keep validating the method,
        // its provider and each supplied key even when the capability is optional.
        if let Some(grant) = capability
            && !matches!(grant, "auth.browser@1" | "auth.refresh@1")
        {
            ensure!(
                m.capabilities.provider.is_some()
                    && m.requires.iter().chain(&m.optional).any(|cap| cap == grant),
                "{method} credentials require a provider and declared {grant}"
            );
        }
    }
    Ok(())
}
pub fn auth_binding(action: &super::UiActionSpec) -> anyhow::Result<Option<AuthBinding>> {
    let Some(binding) = action.binding.as_ref() else {
        return Ok(None);
    };
    Ok(Some(
        serde_json::from_value(binding.clone()).context("unsupported action binding")?,
    ))
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthBinding {
    AuthBrowser {
        purpose: String,
        #[serde(default)]
        post_sync_models: bool,
    },
    AuthRefresh {
        purpose: String,
    },
    SyncModels,
}
// Modifiers only expand specific newly negotiated callbacks. They cannot
// silently broaden a legacy before_request handler or run on their own.
fn validate_gateway_modifiers(grants: &BTreeSet<String>) -> anyhow::Result<()> {
    let begin = grants.contains("gateway.on_begin@1");
    ensure!(
        !grants.contains("gateway.model_map@1") || begin,
        "model remapping requires gateway.on_begin@1"
    );
    ensure!(
        !grants.contains("gateway.request_options@1")
            || begin
            || grants.contains("gateway.on_provider@1"),
        "request options require a request or provider callback"
    );
    Ok(())
}

fn select_api(m: &PluginManifest) -> anyhow::Result<Api> {
    let api = m.plugin_api.as_ref().context("v2 requires plugin_api")?;
    SUPPORTED_APIS
        .iter()
        .filter(|candidate| {
            candidate.major == api.major
                && (api.min_minor..=api.max_minor).contains(&candidate.minor)
        })
        .max_by_key(|candidate| candidate.minor)
        .copied()
        .with_context(|| {
            let supported = SUPPORTED_APIS.iter()
                .map(|v| format!("{}.{}", v.major, v.minor))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "unsupported_version: no common plugin API. Manifest requires {}.{} through {}.{}. This host supports {supported}. Choose a compatible plugin or host version.",
                api.major, api.min_minor, api.major, api.max_minor
            )
        })
}

// Each of these capabilities needs a grant for a key declared under this exact method.
const CREDENTIAL_METHODS: &[(&str, &str)] = &[
    ("auth.browser@1", "auth.complete"),
    ("auth.refresh@1", "auth.refresh"),
    ("auth.checkin@1", "auth.checkin"),
    ("auth.calls@1", "auth.calls"),
    ("auth.actions@1", "auth.action"),
    ("host.reports.accounts@1", "host.reports.accounts"),
    ("provider.account_pool@1", "provider.account_pool"),
    ("auth.interactive@1", "auth.callback"),
    ("auth.import@1", "auth.import"),
];

const AUTH_ORIGIN_CAPABILITIES: [&str; 2] = ["auth.browser@1", "auth.interactive@1"];

enum MissingDeclaration {
    Credential(&'static str),
    AuthOrigin,
    ReportingCapability,
}

impl MissingDeclaration {
    fn hint(self) -> String {
        match self {
            Self::Credential(method) => {
                format!("declare at least one secret key in permissions.credentials[{method:?}]")
            }
            Self::AuthOrigin => "declare an HTTPS origin in permissions.auth_origins".to_owned(),
            Self::ReportingCapability => format!(
                "declare at least one of {} in requires or optional",
                REPORT_CAPABILITIES.join(", ")
            ),
        }
    }
}

// Check whether any valid grant is possible. The user still chooses the actual
// origin, credential keys and reporting grants at installation.
fn missing_declaration(m: &PluginManifest, cap: &str) -> Option<MissingDeclaration> {
    for &(grant, method) in CREDENTIAL_METHODS {
        if cap == grant
            && m.permissions
                .credentials
                .get(method)
                .is_none_or(Vec::is_empty)
        {
            return Some(MissingDeclaration::Credential(method));
        }
    }
    if AUTH_ORIGIN_CAPABILITIES.contains(&cap) && m.permissions.auth_origins.is_empty() {
        return Some(MissingDeclaration::AuthOrigin);
    }
    if cap == "host.reports.accounts@1"
        && !m
            .requires
            .iter()
            .chain(&m.optional)
            .any(|c| REPORT_CAPABILITIES.contains(&c.as_str()))
    {
        return Some(MissingDeclaration::ReportingCapability);
    }
    None
}

impl Api {
    pub(crate) fn supports(self, m: &PluginManifest, cap: &str) -> bool {
        SUPPORTED.contains(&cap)
            && missing_declaration(m, cap).is_none()
            && match cap {
                "auth.browser@1" | "auth.refresh@1" => {
                    m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.permissions.secrets == SecretAccess::OwnNamespace
                }
                "agent.patches@1" => m.capabilities.agent.is_some(),
                "privacy.detect@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.permissions.read_body
                        && !m.permissions.mutate_body
                        && m.permissions.secrets == SecretAccess::None
                        && m.permissions.credentials.is_empty()
                        && m.settings_schema.iter().any(|field| {
                            field.key == "providers_include"
                                && field.kind == SettingFieldKind::StringList
                        })
                }
                "agent.own@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities.agent.is_some()
                }
                "agent.base@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities.agent.is_some()
                        && m.requires.iter().any(|c| c == "agent.patches@1")
                }
                "auth.interactive@1" | "auth.import@1" | "auth.checkin@1" | "auth.calls@1"
                | "auth.actions@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities.provider.is_some()
                        && m.permissions.secrets == SecretAccess::OwnNamespace
                }
                "probe.active@1" => {
                    m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities.probe.as_ref().is_some_and(|p| p.enabled)
                }
                "declarative.rules@1" => {
                    (m.runtime.kind == PluginRuntimeKind::Declarative || !m.extensions.is_empty())
                        && m.declarative.is_some()
                }
                "host.log@1"
                | "host.toast@1"
                | "host.credentials.status@1"
                | "host.read.usage_summary@1" => {
                    self.minor >= 1 && m.runtime.kind == PluginRuntimeKind::NodeStdio
                }
                "host.models.load@1"
                | "host.models.tag@1"
                | "host.usage.report@1"
                | "host.reports.accounts@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities.provider.is_some()
                }
                "host.auth.lock@1" | "host.auth.set@1" | "host.auth.remove@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities.provider.is_some()
                }
                "ui.target@1" => m.runtime.kind == PluginRuntimeKind::NodeStdio,
                "service.read@1" => m.extensions.iter().any(|e| {
                    matches!(
                        e.kind,
                        super::extensions::Registration::Interval {
                            fetch_json: Some(_),
                            ..
                        }
                    )
                }),
                "extensions.plan@1"
                | "request.policy@1"
                | "stream.policy@1"
                | "observe.attempt@1"
                | "observe.turn@1"
                | "observe.reported_model@1"
                | "metrics.own@1"
                | "state.own@1"
                | "health.suggest@1"
                | "operation.bind@1"
                | "route.hint@1"
                | "context.hint@1"
                | "task.interval@1" => !m.extensions.is_empty(),
                "observer.health@1" => {
                    m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities
                            .hooks
                            .contains(&super::HookStage::OnTurnFinished)
                }
                "host.read.providers_list@1" | "host.read.usage_day@1" => {
                    self.minor >= 1
                        && (m.ui.page.is_some() || !m.ui.panels.is_empty())
                        && m.requires.iter().any(|c| c == "ui.page@1")
                }
                "gateway.on_finish@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.permissions.read_body
                }
                "gateway.model_map@1"
                | "gateway.request_options@1"
                | "gateway.on_event@1"
                | "gateway.on_response@1"
                | "gateway.on_begin@1"
                | "gateway.on_provider@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.permissions.read_body
                        && m.permissions.mutate_body
                }
                "auth.vendor_cli@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities.provider.is_some()
                }
                "gateway.on_request@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities
                            .hooks
                            .contains(&super::HookStage::BeforeRequest)
                        && m.permissions.read_body
                        && m.permissions.mutate_body
                }
                c if !c.starts_with("ui.") && direct_callbacks().any(|(_, grant)| grant == c) => {
                    self.minor >= 1 && m.runtime.kind == PluginRuntimeKind::NodeStdio
                }
                "provider.selected_credential@1" => m
                    .capabilities
                    .provider
                    .as_ref()
                    .is_some_and(|p| p.credential_purpose.is_some()),
                "provider.account_pool@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities
                            .provider
                            .as_ref()
                            .is_some_and(|p| p.credential_purpose.is_some())
                        && m.permissions.secrets == SecretAccess::OwnNamespace
                }
                "provider.fetch@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities
                            .provider
                            .as_ref()
                            .is_some_and(|p| !p.fast_path_http)
                        && m.permissions.read_body
                        && m.permissions.mutate_body
                }
                "provider.http@1" | "provider.wire_policy@1" => m.capabilities.provider.is_some(),
                "ui.action@1" => m.runtime.kind == PluginRuntimeKind::NodeStdio,
                "ui.page@1" => self.minor >= 1 && (m.ui.page.is_some() || !m.ui.panels.is_empty()),
                "ui.page.replace@1" => {
                    self.minor >= 1
                        && m.ui
                            .page
                            .as_ref()
                            .is_some_and(|page| page.replaces.is_some())
                }
                "ui.page.service@1" => {
                    self.minor >= 1
                        && m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.ui
                            .page
                            .as_ref()
                            .is_some_and(|page| page.service.is_some())
                }
                "ui.page.options@1" => {
                    self.minor >= 1
                        && (m.ui.page.is_some() || !m.ui.panels.is_empty())
                        && m.capabilities.provider.is_none()
                }
                _ => true,
            }
    }
}

// Check what can run on this host without creating an activation or granting permissions.
pub(crate) fn check_host_requirements(m: &PluginManifest) -> anyhow::Result<()> {
    if m.schema_version != 2 {
        return Ok(());
    }
    let api = select_api(m)?;
    let mut unavailable = Vec::new();
    for cap in &m.requires {
        if api.supports(m, cap) {
            continue;
        }
        let reason = if !SUPPORTED.contains(&cap.as_str()) {
            "unknown to this host".to_owned()
        } else if let Some(missing) = missing_declaration(m, cap) {
            missing.hint()
        } else if let Some(other) = SUPPORTED_APIS.iter().find(|v| v.supports(m, cap)) {
            format!("available on API {}.{}", other.major, other.minor)
        } else {
            "check the declared runtime, capabilities and permissions".to_owned()
        };
        unavailable.push(format!("{cap} ({reason})"));
    }
    ensure!(
        unavailable.is_empty(),
        "missing_capability: {} unavailable for this manifest on plugin API {}.{}",
        unavailable.join(", "),
        api.major,
        api.minor
    );
    Ok(())
}

pub fn offer(
    m: &PluginManifest,
    grants: &[String],
    origins: &[String],
    auth_origins: &[String],
    credential_grants: &[String],
) -> anyhow::Result<Activation> {
    let negotiated = select_api(m)?;
    let mut offered: BTreeSet<_> = BTreeSet::new();
    for cap in grants {
        // Provider settings are changed through host config, which refreshes
        // the provider and authorization revision; optional page-options
        // grants are therefore not recorded on provider activations.
        if cap == "ui.page.options@1"
            && m.capabilities.provider.is_some()
            && m.optional.iter().any(|declared| declared == cap)
        {
            continue;
        }
        let required = m.requires.contains(cap);
        let declared = required || m.optional.contains(cap);
        if !declared || !negotiated.supports(m, cap) {
            // Preview offers the required grants too. A missing declaration cannot be
            // repaired by approving another grant.
            if required && let Some(missing) = missing_declaration(m, cap) {
                anyhow::bail!("missing_capability: {cap} ({})", missing.hint());
            }
            anyhow::bail!("undeclared or unsupported grant: {cap}");
        }
        offered.insert(cap.clone());
    }
    ensure!(
        !offered.contains("host.reports.accounts@1")
            || REPORT_CAPABILITIES.iter().any(|c| offered.contains(*c)),
        "account-scoped reporting requires a reporting grant"
    );
    validate_gateway_modifiers(&offered)?;
    for cap in &m.requires {
        ensure!(negotiated.supports(m, cap), "missing_capability: {cap}");
        ensure!(
            offered.contains(cap),
            "permission_denied: {cap} requires explicit --grant"
        );
    }
    let declared: BTreeSet<_> = m
        .permissions
        .upstream_origins
        .iter()
        .map(|s| origin(s, true))
        .collect::<anyhow::Result<_>>()?;
    let upstream_origins: BTreeSet<_> = origins
        .iter()
        .map(|s| origin(s, true))
        .collect::<anyhow::Result<_>>()?;
    ensure!(
        upstream_origins.is_subset(&declared),
        "permission_denied: upstream origin not declared"
    );
    if let Some(p) = &m.capabilities.provider {
        ensure!(
            upstream_origins.contains(&origin(&p.base_url, false)?),
            "permission_denied: provider origin requires explicit --grant-origin"
        );
    }
    for e in &m.extensions {
        if let super::extensions::Registration::Interval {
            fetch_json: Some(url),
            ..
        } = &e.kind
        {
            ensure!(
                upstream_origins.contains(&origin(url, false)?),
                "permission_denied: scheduled endpoint requires explicit --grant-origin"
            );
        }
    }
    let declared: BTreeSet<_> = m
        .permissions
        .auth_origins
        .iter()
        .map(|s| origin(s, true))
        .collect::<anyhow::Result<_>>()?;
    let auth_origins: BTreeSet<_> = auth_origins
        .iter()
        .map(|s| origin(s, true))
        .collect::<anyhow::Result<_>>()?;
    ensure!(
        auth_origins.is_subset(&declared),
        "permission_denied: auth origin not declared"
    );
    if AUTH_ORIGIN_CAPABILITIES
        .iter()
        .any(|cap| offered.contains(*cap))
    {
        ensure!(
            !auth_origins.is_empty(),
            "permission_denied: browser auth requires --grant-auth-origin"
        )
    }
    let mut credentials: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for spec in credential_grants {
        let (method, key) = spec
            .split_once(':')
            .context("credential grant must use METHOD:KEY")?;
        ensure!(
            m.permissions
                .credentials
                .get(method)
                .is_some_and(|keys| keys.iter().any(|k| k == key)),
            "undeclared credential scope"
        );
        credentials
            .entry(method.into())
            .or_default()
            .insert(key.into());
    }
    for &(cap, method) in CREDENTIAL_METHODS {
        if offered.contains(cap) {
            ensure!(
                credentials.contains_key(method),
                "permission_denied: {cap} requires an explicit --grant-credential {method}:KEY"
            );
        }
    }
    Ok(Activation {
        auth_origins,
        credentials,
        api: negotiated,
        accepted: offered.clone(),
        offered,
        upstream_origins,
        install_revision: uuid::Uuid::new_v4().to_string(),
        grant_revision: uuid::Uuid::new_v4().to_string(),
    })
}
impl Activation {
    pub fn accept(
        &self,
        manifest: &PluginManifest,
        reply: HandshakeReply,
        migrating: bool,
    ) -> anyhow::Result<BTreeSet<String>> {
        ensure!(
            reply.api == self.api,
            "unsupported_version: handshake version mismatch"
        );
        ensure!(
            reply.accepted.is_subset(&self.offered),
            "invalid handshake capability selection"
        );
        ensure!(
            manifest.requires.iter().all(|c| reply.accepted.contains(c)),
            "missing_capability: required capability declined"
        );
        // 1.1 declares which handlers this activation actually serves. Only accepted dynamic
        // handlers are checked; declarations, bound host flows and static registrations are not.
        if reply.api.minor >= 1 {
            use super::extensions::{Event, Registration};
            let accepted = &reply.accepted;
            validate_gateway_modifiers(accepted)?;
            ensure!(
                !accepted.contains("host.reports.accounts@1")
                    || REPORT_CAPABILITIES.iter().any(|c| accepted.contains(*c)),
                "account-scoped reporting requires an accepted report capability"
            );
            let mut required: Vec<&'static str> = Vec::new();
            if accepted.contains("auth.browser@1") {
                required.extend(["auth.begin", "auth.complete"]);
            }
            if accepted.contains("auth.refresh@1") {
                required.push("auth.refresh");
            }
            if accepted.contains("provider.http@1") {
                if accepted.contains("provider.fetch@1") {
                    required.extend(["provider.fetch", "provider.fetch_read"]);
                } else {
                    required.push("provider.prepare_request");
                }
                required.push("provider.list_models");
                if manifest
                    .capabilities
                    .provider
                    .as_ref()
                    .is_some_and(|provider| provider.supports_quota)
                {
                    required.push("provider.fetch_quota");
                }
            }
            if accepted.contains("probe.active@1") {
                required.extend(["probe.plan", "probe.analyze"]);
            }
            if accepted.contains("agent.patches@1")
                && manifest.capabilities.agent.is_some()
                && manifest.runtime.kind == PluginRuntimeKind::NodeStdio
            {
                required.push("agent.render_patches");
            }
            if accepted.contains("observer.health@1") {
                required.push("observer.on_turn_finished");
            }
            required.extend(
                direct_callbacks()
                    .filter_map(|(method, grant)| accepted.contains(grant).then_some(method)),
            );
            if accepted.contains("ui.view@1")
                && manifest.runtime.kind == PluginRuntimeKind::NodeStdio
                && manifest.ui.slots.iter().any(|slot| {
                    !manifest.extensions.iter().any(|extension| {
                        matches!(&extension.kind, Registration::View { slot: covered, .. } if covered == slot)
                    })
                })
            {
                required.push("ui.render");
            }
            if accepted.contains("observe.attempt@1")
                && manifest.extensions.iter().any(|extension| {
                    matches!(
                        &extension.kind,
                        Registration::Subscription {
                            event: Event::Attempt,
                            handler: true,
                            ..
                        }
                    )
                })
            {
                required.push("extension.attempt");
            }
            if accepted.contains("observe.turn@1")
                && manifest.extensions.iter().any(|extension| {
                    matches!(
                        &extension.kind,
                        Registration::Subscription {
                            event: Event::Turn,
                            handler: true,
                            ..
                        }
                    )
                })
            {
                required.push("extension.turn");
            }
            if accepted.contains("task.interval@1")
                && manifest
                    .extensions
                    .iter()
                    .any(|extension| matches!(&extension.kind, Registration::Interval { .. }))
            {
                required.push("extension.tick");
            }
            if migrating
                && accepted.contains("state.own@1")
                && manifest
                    .extensions
                    .iter()
                    .any(|extension| matches!(&extension.kind, Registration::State { .. }))
            {
                required.push("extension.migrate");
            }
            for method in required {
                ensure!(
                    reply.implemented_methods.contains(method),
                    "missing_implementation: {method}"
                );
            }
            if accepted.contains("ui.action@1") {
                let dynamic: Vec<&str> = manifest
                    .ui
                    .actions
                    .iter()
                    .filter(|action| {
                        action.binding.is_none()
                            && !manifest.extensions.iter().any(|extension| {
                                extension.id == action.id
                                    && matches!(&extension.kind, Registration::Action { .. })
                            })
                    })
                    .map(|action| action.id.as_str())
                    .collect();
                if !dynamic.is_empty() {
                    ensure!(
                        reply.implemented_methods.contains("action.run"),
                        "missing_implementation: action.run"
                    );
                    for id in dynamic {
                        ensure!(
                            reply.implemented_actions.contains(id),
                            "missing_implementation: action.run/{id}"
                        );
                    }
                }
            }
        }
        Ok(reply.accepted)
    }
    pub fn permits(&self, cap: &str) -> anyhow::Result<()> {
        ensure!(
            self.accepted.contains(cap),
            "permission_denied: {cap} was not negotiated"
        );
        Ok(())
    }
}
#[derive(Deserialize)]
pub struct HealthSuggestion {
    status: super::HealthStatus,
    confidence: f64,
    ttl_secs: u64,
    #[serde(default)]
    signals: Vec<String>,
}
impl HealthSuggestion {
    pub fn bind(
        self,
        plugin_id: &str,
        provider_id: &str,
        model_id: &str,
        now: u64,
    ) -> Option<super::HealthRecord> {
        if !(0.0..=1.0).contains(&self.confidence)
            || self.ttl_secs == 0
            || self.signals.len() > 16
            || self.signals.iter().any(|s| s.len() > 128)
        {
            return None;
        }
        Some(super::HealthRecord {
            plugin_id: plugin_id.into(),
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            status: self.status,
            confidence: self.confidence,
            summary: self.status.as_str().into(),
            fingerprint_score: None,
            signals: self.signals,
            updated_at_ms: now,
            expires_at_ms: now.saturating_add(1000 * self.ttl_secs.min(3600)),
        })
    }
}

/// Only allowlisted fields from a v2 JSON-RPC fault can escape into a CLI/API response.
#[derive(Debug, serde::Deserialize, serde::Serialize, thiserror::Error)]
#[error("plugin RPC {jsonrpc_code}: {code}")]
pub struct RpcFault {
    pub jsonrpc_code: i64,
    pub code: String,
    pub retryable: bool,
    pub committed: Option<bool>,
    pub stage: Option<String>,
}

/// Bounded semantic input only. UI clients can render this without evaluating plugin code.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionSchema {
    #[serde(rename = "type")]
    pub kind: String,
    pub properties: BTreeMap<String, ActionProperty>,
    #[serde(default)]
    pub required: BTreeSet<String>,
    #[serde(default, rename = "additionalProperties")]
    pub additional: bool,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionProperty {
    #[serde(rename = "type")]
    pub kind: String,
}
impl ActionSchema {
    fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.kind == "object" && !self.additional && self.properties.len() <= 32,
            "input_schema must be a closed object with at most 32 properties"
        );
        for (key, prop) in &self.properties {
            super::validate_setting_key(key)?;
            ensure!(
                matches!(
                    prop.kind.as_str(),
                    "string" | "integer" | "number" | "boolean"
                ),
                "unsupported action property type"
            );
        }
        ensure!(
            self.required
                .iter()
                .all(|key| self.properties.contains_key(key)),
            "unknown required action property"
        );
        Ok(())
    }
    pub fn check(&self, input: &Value) -> anyhow::Result<()> {
        let obj = input
            .as_object()
            .context("invalid_input: action expects an object")?;
        ensure!(
            self.required.iter().all(|k| obj.contains_key(k)),
            "invalid_input: missing required action field"
        );
        for (key, val) in obj {
            let prop = self
                .properties
                .get(key)
                .context("invalid_input: undeclared action field")?;
            let valid = match prop.kind.as_str() {
                "string" => val.as_str().is_some_and(|s| s.len() <= 4096),
                "integer" => val.is_i64() || val.is_u64(),
                "number" => val.is_number(),
                "boolean" => val.is_boolean(),
                _ => false,
            };
            ensure!(valid, "invalid_input: wrong action field type");
        }
        Ok(())
    }
}
