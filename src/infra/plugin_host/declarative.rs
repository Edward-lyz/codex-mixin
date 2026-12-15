use std::collections::{BTreeMap, HashSet};

use regex::Regex;
use serde_json::{Value, json};

use crate::plugin::{
    CompiledRedactionRule, HealthObserverSpec, HealthRecord, HealthStatus, ParamOverrideSpec,
    PluginRuntimeKind, RedactionAction, RedactionOutcome, RedactionRuleSpec, RedactionSession,
    UiBadge, UiBlock, UiKeyValue, UiStatCard, UiTone, UiView,
};

use super::store::{LoadedPlugin, TelemetryStore, effective_settings};

#[derive(Clone, Debug)]
pub struct CompiledParamOverride {
    scoped: bool,
    pub model_regex: Option<Regex>,
    pub provider_regex: Option<Regex>,
    pub set_fields: BTreeMap<String, Value>,
    pub remove_fields: Vec<String>,
    pub prepend_system_prompt: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ScopedRedactionPlugin {
    pub plugin_id: String,
    pub rules: Vec<CompiledRedactionRule>,
    pub(crate) required_policy: bool,
    invalid_policy: bool,
    pub providers_include: HashSet<String>,
    pub providers_exclude: HashSet<String>,
}

impl ScopedRedactionPlugin {
    pub fn applies_to(&self, provider_id: &str) -> bool {
        if self.providers_exclude.contains(provider_id) {
            return false;
        }
        self.providers_include.is_empty() || self.providers_include.contains(provider_id)
    }
}

#[derive(Clone, Debug, Default)]
pub struct CompiledDeclarative {
    pub(crate) scoped_stream: bool,
    pub context_limits: BTreeMap<String, u64>,
    pub preferred_fallbacks: BTreeMap<String, String>,
    pub redaction_plugins: Vec<ScopedRedactionPlugin>,
    pub param_overrides: Vec<CompiledParamOverride>,
    pub strip_think_tags: bool,
    pub guard_empty_reply: bool,
    pub health_observers: Vec<(LoadedPlugin, HealthObserverSpec)>,
}

fn rule_settings(plugin: &LoadedPlugin) -> BTreeMap<String, Value> {
    let settings = effective_settings(&plugin.manifest, &plugin.record.settings);
    if plugin.manifest.schema_version == 1 {
        return settings;
    }
    plugin
        .manifest
        .declarative
        .as_ref()
        .into_iter()
        .flat_map(|d| d.setting_bindings.iter())
        .filter_map(|(role, key)| settings.get(key).map(|v| (role.clone(), v.clone())))
        .collect()
}

impl CompiledDeclarative {
    pub fn compile(plugins: &[LoadedPlugin]) -> Self {
        let mut out = Self::default();
        for plugin in plugins {
            if plugin.record.enabled && plugin.allows("extensions.plan@1") {
                for ext in &plugin.manifest.extensions {
                    use crate::plugin::extensions::Registration;
                    match &ext.kind {
                        Registration::ContextHint {
                            model,
                            window_tokens,
                        } => {
                            let limit = out
                                .context_limits
                                .entry(model.clone())
                                .or_insert(*window_tokens);
                            *limit = (*limit).min(*window_tokens);
                        }
                        Registration::RouteHint { source, prefer } => {
                            // A disputed preference falls back to the user's original order.
                            let slot = out
                                .preferred_fallbacks
                                .entry(source.clone())
                                .or_insert_with(|| prefer.clone());
                            if slot != prefer {
                                slot.clear();
                            }
                        }
                        _ => {}
                    }
                }
            }
            if !plugin.record.enabled
                || !plugin.allows("declarative.rules@1")
                || (plugin.manifest.runtime.kind != PluginRuntimeKind::Declarative
                    && plugin.manifest.extensions.is_empty())
            {
                continue;
            }
            let Some(spec) = &plugin.manifest.declarative else {
                continue;
            };
            let settings = rule_settings(plugin);
            compile_redaction_plugin(&mut out, plugin, spec, &settings);
            let scoped = !plugin.manifest.extensions.is_empty();
            compile_param_overrides(&mut out, spec, scoped);
            if scoped && let Some(filter) = &spec.stream_filter {
                out.scoped_stream |= settings
                    .get("strip_think_tags")
                    .and_then(Value::as_bool)
                    .unwrap_or(filter.strip_think_tags)
                    || settings
                        .get("guard_empty_reply")
                        .and_then(Value::as_bool)
                        .unwrap_or(filter.guard_empty_reply);
            }
            compile_stream_filters(&mut out, spec, &settings);
            compile_health_observer(&mut out, plugin, spec, &settings);
        }
        out
    }

    pub fn has_before_request(&self) -> bool {
        !self.redaction_plugins.is_empty() || !self.param_overrides.is_empty()
    }

    pub fn has_stream_filters(&self) -> bool {
        self.strip_think_tags || self.guard_empty_reply
    }

    pub fn redacts(&self, provider: &str) -> bool {
        self.redaction_plugins
            .iter()
            .any(|p| p.applies_to(provider))
    }

    pub(crate) fn has_required_policy(&self, provider: &str) -> bool {
        self.redaction_plugins
            .iter()
            .any(|plugin| plugin.required_policy && plugin.applies_to(provider))
    }

    pub(crate) fn requires_official_plan(&self, provider: &str, model: &str) -> bool {
        self.scoped_stream
            || self.has_required_policy(provider)
            || self.param_overrides.iter().any(|r| {
                r.scoped
                    && r.provider_regex
                        .as_ref()
                        .is_none_or(|re| re.is_match(provider))
                    && r.model_regex.as_ref().is_none_or(|re| re.is_match(model))
            })
    }

    pub(crate) fn apply_required_policy(
        &self,
        provider: &str,
        session_id: &str,
        key: &[u8],
        body: &mut Value,
    ) -> Result<Option<RedactionSession>, String> {
        self.check_required_policy(provider)?;
        let model = body["model"].as_str().unwrap_or_default().to_owned();
        apply_param_overrides(&self.param_overrides, provider, &model, body, true)?;
        let rules = self
            .redaction_plugins
            .iter()
            .filter(|plugin| plugin.required_policy && plugin.applies_to(provider))
            .flat_map(|plugin| plugin.rules.iter().cloned())
            .collect::<Vec<_>>();
        redaction_result(crate::plugin::redaction::redact_request_body(
            body, &rules, key, session_id,
        ))
    }
    pub fn changes(&self, provider: &str, model: &str) -> bool {
        self.redacts(provider)
            || self.has_stream_filters()
            || self.param_overrides.iter().any(|r| {
                r.provider_regex
                    .as_ref()
                    .is_none_or(|re| re.is_match(provider))
                    && r.model_regex.as_ref().is_none_or(|re| re.is_match(model))
            })
    }
    pub fn apply_before_request(
        &self,
        provider_id: &str,
        model_id: &str,
        session_id: &str,
        hmac_secret: &[u8],
        body: &mut Value,
        replay: &mut [&mut Value],
    ) -> Result<Option<RedactionSession>, String> {
        self.check_required_policy(provider_id)?;
        apply_param_overrides(&self.param_overrides, provider_id, model_id, body, false)?;
        let mut active_rules: Vec<CompiledRedactionRule> = Vec::new();
        for plugin in &self.redaction_plugins {
            if plugin.applies_to(provider_id) {
                active_rules.extend(plugin.rules.iter().cloned());
            }
        }
        if active_rules.is_empty() {
            return Ok(None);
        }
        redaction_result(crate::plugin::redaction::redact_request_parts(
            std::iter::once(body).chain(replay.iter_mut().map(|r| &mut **r)),
            &active_rules,
            hmac_secret,
            session_id,
        ))
    }

    fn check_required_policy(&self, provider: &str) -> Result<(), String> {
        if self
            .redaction_plugins
            .iter()
            .any(|plugin| plugin.invalid_policy && plugin.applies_to(provider))
        {
            return Err("required request policy could not be compiled".to_owned());
        }
        Ok(())
    }
}

fn redaction_result(outcome: RedactionOutcome) -> Result<Option<RedactionSession>, String> {
    match outcome {
        RedactionOutcome::Unchanged => Ok(None),
        RedactionOutcome::Masked(session) => Ok(Some(session)),
        RedactionOutcome::Rejected { label, .. } => {
            Err(format!("request blocked by redaction rule: {label}"))
        }
    }
}

fn compile_redaction_plugin(
    out: &mut CompiledDeclarative,
    plugin: &LoadedPlugin,
    spec: &crate::plugin::DeclarativeSpec,
    settings: &BTreeMap<String, Value>,
) {
    let plan_rules = (!plugin.manifest.extensions.is_empty()).then(|| {
        use crate::plugin::extensions::Registration;
        plugin
            .manifest
            .extensions
            .iter()
            .filter(|registration| {
                plugin.allows("request.policy@1")
                    && plugin
                        .record
                        .plan
                        .as_ref()
                        .is_some_and(|receipt| receipt.scopes.contains_key(&registration.id))
            })
            .filter_map(|registration| match &registration.kind {
                Registration::Transform { rule } => Some(rule.as_str()),
                _ => None,
            })
            .collect::<HashSet<_>>()
    });
    let allows_rule = |rule: &str| {
        plan_rules
            .as_ref()
            .is_none_or(|rules| rules.contains("*") || rules.contains(rule))
    };
    let mut rules = Vec::new();
    let mut invalid_policy = false;
    let reversible = settings
        .get("reversible")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    for rule in &spec.redaction_rules {
        if !allows_rule(&rule.id) {
            continue;
        }
        let enabled_override = settings
            .get(&format!("rule_{}", rule.id))
            .and_then(Value::as_bool);
        if !enabled_override.unwrap_or(rule.enabled) {
            continue;
        }
        let mut adjusted = rule.clone();
        if !reversible && adjusted.action == RedactionAction::MaskReversible {
            adjusted.action = RedactionAction::MaskPermanent;
        }
        match CompiledRedactionRule::compile(&adjusted) {
            Ok(compiled) => rules.push(compiled),
            Err(error) => {
                invalid_policy |= plan_rules.is_some();
                tracing::warn!(
                    plugin_id = %plugin.manifest.id,
                    rule_id = %rule.id,
                    error = %error,
                    "invalid redaction rule"
                );
            }
        }
    }
    if allows_rule("*")
        && let Some(custom_patterns) = settings.get("custom_patterns").and_then(Value::as_array)
    {
        for (idx, item) in custom_patterns.iter().enumerate() {
            let Some(pattern) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let custom_spec = RedactionRuleSpec {
                id: format!("custom_{idx}"),
                label: format!("Custom Rule {}", idx + 1),
                kind_tag: "CUSTOM".to_owned(),
                pattern: pattern.to_owned(),
                action: if reversible {
                    RedactionAction::MaskReversible
                } else {
                    RedactionAction::MaskPermanent
                },
                enabled: true,
            };
            if let Ok(compiled) = CompiledRedactionRule::compile(&custom_spec) {
                rules.push(compiled);
            } else {
                invalid_policy |= plan_rules.is_some();
            }
        }
    }
    if rules.is_empty() && !invalid_policy {
        return;
    }
    for rule in &mut rules {
        rule.owner.clone_from(&plugin.manifest.id);
    }
    out.redaction_plugins.push(ScopedRedactionPlugin {
        plugin_id: plugin.manifest.id.clone(),
        rules,
        required_policy: plan_rules.is_some(),
        invalid_policy,
        providers_include: string_set_setting(settings, "providers_include"),
        providers_exclude: string_set_setting(settings, "providers_exclude"),
    });
}

fn compile_param_overrides(
    out: &mut CompiledDeclarative,
    spec: &crate::plugin::DeclarativeSpec,
    scoped: bool,
) {
    for rule in &spec.param_overrides {
        let Ok(compiled) = compile_one_override(rule, scoped) else {
            continue;
        };
        out.param_overrides.push(compiled);
    }
}

fn compile_one_override(
    spec: &ParamOverrideSpec,
    scoped: bool,
) -> anyhow::Result<CompiledParamOverride> {
    Ok(CompiledParamOverride {
        scoped,
        model_regex: spec.model_pattern.as_deref().map(Regex::new).transpose()?,
        provider_regex: spec
            .provider_pattern
            .as_deref()
            .map(Regex::new)
            .transpose()?,
        set_fields: spec.set_fields.clone(),
        remove_fields: spec.remove_fields.clone(),
        prepend_system_prompt: spec.prepend_system_prompt.clone(),
    })
}

fn compile_stream_filters(
    out: &mut CompiledDeclarative,
    spec: &crate::plugin::DeclarativeSpec,
    settings: &BTreeMap<String, Value>,
) {
    if let Some(filter) = &spec.stream_filter {
        let strip = settings
            .get("strip_think_tags")
            .and_then(Value::as_bool)
            .unwrap_or(filter.strip_think_tags);
        let guard = settings
            .get("guard_empty_reply")
            .and_then(Value::as_bool)
            .unwrap_or(filter.guard_empty_reply);
        out.strip_think_tags |= strip;
        out.guard_empty_reply |= guard;
    }
}

fn compile_health_observer(
    out: &mut CompiledDeclarative,
    plugin: &LoadedPlugin,
    spec: &crate::plugin::DeclarativeSpec,
    settings: &BTreeMap<String, Value>,
) {
    if let Some(observer) = &spec.health_observer {
        let enabled = settings
            .get("auto_degrade")
            .and_then(Value::as_bool)
            .unwrap_or(observer.enabled);
        if !enabled {
            return;
        }
        let mut adjusted = observer.clone();
        if let Some(threshold) = settings
            .get("failure_threshold")
            .and_then(Value::as_u64)
            .filter(|v| *v >= 1 && *v <= 50)
        {
            adjusted.consecutive_failures_degraded = threshold as u32;
        }
        if let Some(slow_ms) = settings
            .get("slow_ttft_ms")
            .and_then(Value::as_u64)
            .filter(|v| *v >= 500)
        {
            adjusted.slow_ttft_ms = slow_ms;
        }
        out.health_observers.push((plugin.clone(), adjusted));
    }
}

fn apply_param_overrides(
    rules: &[CompiledParamOverride],
    provider_id: &str,
    model_id: &str,
    body: &mut Value,
    scoped_only: bool,
) -> Result<(), String> {
    let mut writes = BTreeMap::new();
    for rule in rules {
        if scoped_only && !rule.scoped {
            continue;
        }
        if let Some(regex) = &rule.provider_regex
            && !regex.is_match(provider_id)
        {
            continue;
        }
        if let Some(regex) = &rule.model_regex
            && !regex.is_match(model_id)
        {
            continue;
        }
        for key in rule.set_fields.keys().chain(&rule.remove_fields) {
            if let Some(previous_scoped) = writes.insert(key, rule.scoped)
                && (previous_scoped || rule.scoped)
            {
                return Err(format!("conflicting plugin writes to request field: {key}"));
            }
        }
        if let Some(map) = body.as_object_mut() {
            for (key, value) in &rule.set_fields {
                map.insert(key.clone(), value.clone());
            }
            for key in &rule.remove_fields {
                map.remove(key);
            }
        }
        if let Some(prompt) = &rule.prepend_system_prompt {
            prepend_instructions(body, prompt);
        }
    }
    Ok(())
}

fn prepend_instructions(body: &mut Value, prompt: &str) {
    let existing = body
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or("");
    let next = if existing.is_empty() {
        prompt.to_owned()
    } else {
        format!("{prompt}\n\n{existing}")
    };
    body["instructions"] = json!(next);
}

fn string_set_setting(settings: &BTreeMap<String, Value>, key: &str) -> HashSet<String> {
    settings
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn render_declarative_view(
    plugin: &LoadedPlugin,
    telemetry: &TelemetryStore,
    health: &[HealthRecord],
) -> UiView {
    let settings = rule_settings(plugin);
    let mut blocks = Vec::new();
    let mut badges = vec![
        UiBadge {
            label: if plugin.record.enabled {
                "Enabled".to_owned()
            } else {
                "Disabled".to_owned()
            },
            tone: if plugin.record.enabled {
                UiTone::Success
            } else {
                UiTone::Neutral
            },
        },
        UiBadge {
            label: "Pure Rust".to_owned(),
            tone: UiTone::Primary,
        },
    ];
    if let Some(spec) = &plugin.manifest.declarative {
        push_redaction_blocks(&mut blocks, spec, &settings, telemetry);
        push_observer_blocks(&mut blocks, &mut badges, spec, telemetry, health);
        push_stream_filter_blocks(&mut blocks, spec, &settings);
    }
    if let Some(agent) = &plugin.manifest.capabilities.agent {
        push_agent_blocks(&mut blocks, agent);
    }
    UiView {
        plugin_id: plugin.manifest.id.clone(),
        title: plugin.manifest.name.clone(),
        subtitle: Some(plugin.manifest.description.clone()),
        badges,
        blocks,
    }
}

fn push_redaction_blocks(
    blocks: &mut Vec<UiBlock>,
    spec: &crate::plugin::DeclarativeSpec,
    settings: &BTreeMap<String, Value>,
    telemetry: &TelemetryStore,
) {
    if spec.redaction_rules.is_empty() {
        return;
    }
    let active_count = spec
        .redaction_rules
        .iter()
        .filter(|rule| {
            settings
                .get(&format!("rule_{}", rule.id))
                .and_then(Value::as_bool)
                .unwrap_or(rule.enabled)
        })
        .count();
    blocks.push(UiBlock::SummaryCards {
        cards: vec![
            UiStatCard {
                label: "Active Rules".to_owned(),
                value: active_count.to_string(),
                sublabel: Some(format!("of {} built-in", spec.redaction_rules.len())),
                tone: UiTone::Primary,
            },
            UiStatCard {
                label: "Masked Secrets".to_owned(),
                value: telemetry.total_masked.to_string(),
                sublabel: Some("Session-deterministic".to_owned()),
                tone: UiTone::Success,
            },
            UiStatCard {
                label: "Stream Restored".to_owned(),
                value: telemetry.total_restored.to_string(),
                sublabel: Some("64B lookahead FSM".to_owned()),
                tone: UiTone::Neutral,
            },
        ],
    });
    let rows = spec
        .redaction_rules
        .iter()
        .map(|rule| {
            let on = settings
                .get(&format!("rule_{}", rule.id))
                .and_then(Value::as_bool)
                .unwrap_or(rule.enabled);
            vec![
                rule.label.clone(),
                rule.kind_tag.clone(),
                if on { "Active" } else { "Off" }.to_owned(),
            ]
        })
        .collect();
    blocks.push(UiBlock::Table {
        title: "Redaction Rules".to_owned(),
        columns: vec!["Rule".to_owned(), "Tag".to_owned(), "Status".to_owned()],
        rows,
    });
}

fn push_observer_blocks(
    blocks: &mut Vec<UiBlock>,
    badges: &mut Vec<UiBadge>,
    spec: &crate::plugin::DeclarativeSpec,
    telemetry: &TelemetryStore,
    health: &[HealthRecord],
) {
    if spec.health_observer.is_none() {
        return;
    }
    let total_reqs: u64 = telemetry.targets.values().map(|s| s.requests).sum();
    let total_errs: u64 = telemetry.targets.values().map(|s| s.errors).sum();
    let degraded = health
        .iter()
        .filter(|item| item.status != HealthStatus::Healthy)
        .count();
    if degraded > 0 {
        badges.push(UiBadge {
            label: format!("{degraded} degraded"),
            tone: UiTone::Warning,
        });
    }
    blocks.push(UiBlock::SummaryCards {
        cards: vec![
            UiStatCard {
                label: "Observed Models".to_owned(),
                value: telemetry.targets.len().to_string(),
                sublabel: None,
                tone: UiTone::Primary,
            },
            UiStatCard {
                label: "Observed Requests".to_owned(),
                value: total_reqs.to_string(),
                sublabel: Some(format!("{total_errs} errors")),
                tone: if total_errs > 0 {
                    UiTone::Warning
                } else {
                    UiTone::Success
                },
            },
            UiStatCard {
                label: "Degraded Targets".to_owned(),
                value: degraded.to_string(),
                sublabel: Some("Auto-deprioritized in failover".to_owned()),
                tone: if degraded > 0 {
                    UiTone::Danger
                } else {
                    UiTone::Success
                },
            },
        ],
    });
    let rows = telemetry
        .targets
        .values()
        .map(|stats| telemetry_table_row(stats, health))
        .collect();
    blocks.push(UiBlock::Table {
        title: "Model Telemetry".to_owned(),
        columns: vec![
            "Target".to_owned(),
            "Health".to_owned(),
            "Reqs".to_owned(),
            "Avg TTFT".to_owned(),
            "Speed".to_owned(),
            "Cache Hit".to_owned(),
        ],
        rows,
    });
}

fn telemetry_table_row(
    stats: &super::store::TargetTelemetryStats,
    health: &[HealthRecord],
) -> Vec<String> {
    let ttft = stats
        .avg_ttft_ms()
        .map(|ms| format!("{ms}ms"))
        .unwrap_or_else(|| "-".to_owned());
    let speed = stats
        .avg_tpot_tok_per_sec()
        .map(|v| format!("{v:.1} tok/s"))
        .unwrap_or_else(|| "-".to_owned());
    let cache = stats
        .cache_hit_ratio()
        .map(|ratio| format!("{:.0}%", ratio * 100.0))
        .unwrap_or_else(|| "-".to_owned());
    let status = health
        .iter()
        .find(|h| h.provider_id == stats.provider_id && h.model_id == stats.model_id)
        .map(|h| h.status.as_str())
        .unwrap_or("healthy");
    vec![
        format!("{}/{}", stats.provider_id, stats.model_id),
        status.to_owned(),
        stats.requests.to_string(),
        ttft,
        speed,
        cache,
    ]
}

fn push_stream_filter_blocks(
    blocks: &mut Vec<UiBlock>,
    spec: &crate::plugin::DeclarativeSpec,
    settings: &BTreeMap<String, Value>,
) {
    let Some(filter) = &spec.stream_filter else {
        return;
    };
    let strip = settings
        .get("strip_think_tags")
        .and_then(Value::as_bool)
        .unwrap_or(filter.strip_think_tags);
    let guard = settings
        .get("guard_empty_reply")
        .and_then(Value::as_bool)
        .unwrap_or(filter.guard_empty_reply);
    blocks.push(UiBlock::KeyValues {
        title: "Stream Guards".to_owned(),
        items: vec![
            UiKeyValue {
                key: "Strip <think> tags".to_owned(),
                value: if strip { "Enabled" } else { "Disabled" }.to_owned(),
            },
            UiKeyValue {
                key: "Guard empty reasoning-only replies".to_owned(),
                value: if guard { "Enabled" } else { "Disabled" }.to_owned(),
            },
        ],
    });
}

fn push_agent_blocks(blocks: &mut Vec<UiBlock>, agent: &crate::plugin::AgentTemplateCapability) {
    let config_files = if !agent.files.is_empty() {
        agent.files.len()
    } else if agent.relative_config_path.is_some() {
        1
    } else {
        0
    };
    let mut items = vec![
        UiKeyValue {
            key: "Agent ID".to_owned(),
            value: agent.id.clone(),
        },
        UiKeyValue {
            key: "Display Name".to_owned(),
            value: agent.name.clone(),
        },
        UiKeyValue {
            key: "Config Files".to_owned(),
            value: config_files.to_string(),
        },
    ];
    if !agent.detect_binaries.is_empty() {
        items.push(UiKeyValue {
            key: "Detect Binaries".to_owned(),
            value: agent.detect_binaries.join(", "),
        });
    }
    blocks.push(UiBlock::KeyValues {
        title: "Agent Integration".to_owned(),
        items,
    });
}
