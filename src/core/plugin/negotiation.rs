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
    "probe.active@1",
    "auth.browser@1",
    "auth.refresh@1",
    "declarative.rules@1",
    "observer.health@1",
    "provider.http@1",
    "provider.selected_credential@1",
    "provider.wire_policy@1",
    "ui.action@1",
    "ui.view@1",
];
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Api {
    pub major: u32,
    pub minor: u32,
}
pub const CURRENT: Api = Api { major: 1, minor: 0 };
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
}

pub fn diagnostics() -> serde_json::Value {
    serde_json::json!({"manifest_schemas":[1,2],"experimental_schema":1,"stable_api":CURRENT,"plugin_apis":[CURRENT],
        "implemented_capabilities":SUPPORTED,"active_ui_slots":["plugin_detail","quota_wall","dashboard_card","provider_badge","model_row"],"runtimes":["declarative","node_stdio"],"reverse_rpc":false})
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
        ensure!(
            (matches!(
                method.as_str(),
                "provider.prepare_request"
                    | "provider.fetch_quota"
                    | "provider.list_models"
                    | "auth.complete"
                    | "auth.refresh"
            ) || method.strip_prefix("action.run/").is_some_and(|id| m
                .ui
                .actions
                .iter()
                .any(|action| action.id == id && action.binding.is_none())))
                && m.permissions.secrets == SecretAccess::OwnNamespace
                && keys.iter().all(|key| credential_candidates(m, key).is_ok()),
            "v2 credentials must be declared secret settings scoped to a provider method"
        );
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
pub fn offer(
    m: &PluginManifest,
    grants: &[String],
    origins: &[String],
    auth_origins: &[String],
    credential_grants: &[String],
) -> anyhow::Result<Activation> {
    let api = m.plugin_api.as_ref().context("v2 requires plugin_api")?;
    ensure!(
        api.major == CURRENT.major && (api.min_minor..=api.max_minor).contains(&CURRENT.minor),
        "unsupported_version: no common plugin API"
    );
    let supported = |cap: &str| {
        SUPPORTED.contains(&cap)
            && match cap {
                "auth.browser@1" | "auth.refresh@1" => {
                    m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.permissions.secrets == SecretAccess::OwnNamespace
                }
                "agent.patches@1" => m.capabilities.agent.is_some(),
                "probe.active@1" => {
                    m.runtime.kind == PluginRuntimeKind::NodeStdio
                        && m.capabilities.probe.as_ref().is_some_and(|p| p.enabled)
                }
                "declarative.rules@1" => {
                    (m.runtime.kind == PluginRuntimeKind::Declarative || !m.extensions.is_empty())
                        && m.declarative.is_some()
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
                "provider.selected_credential@1" => m
                    .capabilities
                    .provider
                    .as_ref()
                    .is_some_and(|p| p.credential_purpose.is_some()),
                "provider.http@1" | "provider.wire_policy@1" => m.capabilities.provider.is_some(),
                "ui.action@1" => m.runtime.kind == PluginRuntimeKind::NodeStdio,
                _ => true,
            }
    };
    let offered: BTreeSet<_> = grants
        .iter()
        .map(|cap| {
            ensure!(
                supported(cap) && m.requires.iter().chain(&m.optional).any(|c| c == cap),
                "undeclared or unsupported grant: {cap}"
            );
            Ok(cap.clone())
        })
        .collect::<anyhow::Result<_>>()?;
    for cap in &m.requires {
        ensure!(supported(cap), "missing_capability: {cap}");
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
    if offered.contains("auth.browser@1") {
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
    for (cap, method) in [
        ("auth.browser@1", "auth.complete"),
        ("auth.refresh@1", "auth.refresh"),
    ] {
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
        api: CURRENT,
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
