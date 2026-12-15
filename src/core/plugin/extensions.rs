//! Registration IDs are local to an installation. Effect and event names, never
//! a package ID or an action label, select a host capability.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};

use super::{PluginManifest, PluginRuntimeKind, UiSlot, validate_plugin_id};

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Extension {
    pub id: String,
    #[serde(flatten)]
    pub kind: Registration,
}

impl Extension {
    pub fn id(&self) -> &str {
        &self.id
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum Registration {
    /// Select all compiled rules or a named rule from this package.
    #[serde(rename = "transform@1")]
    Transform { rule: String },
    #[serde(rename = "subscription@1")]
    Subscription {
        event: Event,
        fields: Vec<String>,
        #[serde(default)]
        providers: Vec<String>,
        #[serde(default)]
        models: Vec<String>,
        #[serde(default)]
        handler: bool,
    },
    #[serde(rename = "counter@1")]
    Counter { from: String, sum: String },
    #[serde(rename = "ratio@1")]
    Ratio {
        numerator: String,
        denominator: String,
    },
    #[serde(rename = "view@1")]
    View { slot: UiSlot, cards: Vec<Card> },
    #[serde(rename = "action@1")]
    Action {
        effect: Effect,
        #[serde(default)]
        targets: Vec<String>,
    },
    #[serde(rename = "state@1")]
    State { version: u32 },
    #[serde(rename = "route_hint@1")]
    RouteHint { source: String, prefer: String },
    #[serde(rename = "context_hint@1")]
    ContextHint { model: String, window_tokens: u64 },
    #[serde(rename = "interval@1")]
    Interval {
        seconds: u64,
        /// Fixed at approval time. The callback cannot select a destination.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fetch_json: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub enum Effect {
    #[serde(rename = "metrics.reset")]
    Reset,
    #[serde(rename = "health.clear")]
    ClearHealth,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub enum Event {
    #[serde(rename = "attempt.finished")]
    Attempt,
    #[serde(rename = "turn.finished")]
    Turn,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Card {
    pub label: String,
    #[serde(default)]
    pub translations: BTreeMap<String, String>,
    pub value: String,
    #[serde(default)]
    pub percent: bool,
}

impl Registration {
    pub(crate) fn capability(&self) -> &'static str {
        match self {
            Self::Transform { .. } => "request.policy@1",
            Self::Subscription {
                event: Event::Attempt,
                ..
            } => "observe.attempt@1",
            Self::Subscription {
                event: Event::Turn, ..
            } => "observe.turn@1",
            Self::Counter { .. } | Self::Ratio { .. } => "metrics.own@1",
            Self::View { .. } => "ui.view@1",
            Self::Action { .. } => "operation.bind@1",
            Self::State { .. } => "state.own@1",
            Self::RouteHint { .. } => "route.hint@1",
            Self::ContextHint { .. } => "context.hint@1",
            Self::Interval { .. } => "task.interval@1",
        }
    }
}

// Keep the per-package work and cardinality bounded, even for untrusted manifests.
const MAX_REGISTRATIONS: usize = 128;
const MAX_SELECTORS: usize = 64;
// A background callback must not become a busy poll or keep arbitrary durations.
pub(crate) const MIN_INTERVAL_SECS: u64 = 60;
const DAY_SECS: u64 = 86_400;

pub(crate) fn validate(m: &PluginManifest) -> anyhow::Result<()> {
    use Registration::*;
    let required = |cap: &str| m.requires.iter().any(|c| c == cap);
    if m.extensions.is_empty() {
        ensure!(!required("extensions.plan@1"), "missing extensions");
        return Ok(());
    }
    ensure!(
        required("extensions.plan@1") && m.extensions.len() <= MAX_REGISTRATIONS,
        "extensions require extensions.plan@1 and bounded registrations"
    );
    let mut entries = BTreeMap::new();
    let mut unique = BTreeSet::new();
    let node = m.runtime.kind == PluginRuntimeKind::NodeStdio;
    for item in &m.extensions {
        validate_plugin_id(&item.id)?;
        ensure!(
            entries.insert(item.id.as_str(), &item.kind).is_none(),
            "duplicate registration: {}",
            item.id
        );
        ensure!(
            required(item.kind.capability()),
            "registration requires {}",
            item.kind.capability()
        );
    }
    for action in &m.ui.actions {
        ensure!(unique.insert(&action.id), "duplicate action");
    }
    if let Some(d) = &m.declarative {
        let blanket = m
            .extensions
            .iter()
            .any(|e| matches!(&e.kind,Transform{rule} if rule=="*"));
        ensure!(
            blanket
                || (d.param_overrides.is_empty()
                    && d.stream_filter.is_none()
                    && !d.setting_bindings.contains_key("custom_patterns")
                    && d.redaction_rules.iter().all(|r| m
                        .extensions
                        .iter()
                        .any(|e| matches!(&e.kind,Transform{rule} if rule==&r.id)))),
            "unregistered policy: declare transform@1 for each rule, or * for the complete policy"
        );
        if !d.redaction_rules.is_empty()
            || !d.param_overrides.is_empty()
            || d.setting_bindings.contains_key("custom_patterns")
        {
            ensure!(
                required("request.policy@1")
                    && m.permissions.read_body
                    && m.permissions.mutate_body,
                "missing request policy authorization"
            );
        }
        if d.stream_filter.is_some()
            || d.redaction_rules
                .iter()
                .any(|r| r.action == super::RedactionAction::MaskReversible)
            || d.setting_bindings.contains_key("custom_patterns")
        {
            ensure!(
                required("stream.policy@1"),
                "missing stream policy authorization"
            );
        }
        if let Some(h) = &d.health_observer {
            ensure!(m.extensions.iter().any(|e|matches!(&e.kind,Subscription{event:Event::Attempt,fields,..}
                if ["outcome.error","timings.ttft_ms"].iter().all(|name| fields.iter().any(|s|s==name)))),
                "health observer requires attempt outcomes and TTFT");
            ensure!(
                (1..=3600).contains(&h.degraded_ttl_secs)
                    && h.consecutive_failures_degraded > 0
                    && h.slow_ttft_ms > 0,
                "invalid health observer limits"
            );
        }
        let mut ids = BTreeSet::new();
        for rule in &d.param_overrides {
            ensure!(
                rule.set_fields
                    .keys()
                    .chain(&rule.remove_fields)
                    .all(|key| !matches!(
                        key.as_str(),
                        "model" | "stream" | "previous_response_id" | "input" | "messages"
                    )),
                "cannot override routing, streaming or message fields"
            );
        }
        ensure!(
            d.redaction_rules.iter().all(|r| ids.insert(&r.id)),
            "duplicate redaction rule"
        );
    }
    let counter = |id: &str| matches!(entries.get(id), Some(Counter { .. }));
    let mut views = BTreeSet::new();
    let mut policies = BTreeSet::new();
    for item in &m.extensions {
        match &item.kind {
            Transform { rule } => {
                ensure!(
                    m.declarative.as_ref().is_some_and(
                        |d| rule == "*" || d.redaction_rules.iter().any(|r| &r.id == rule)
                    ),
                    "transform references unknown rule"
                )
            }
            Subscription {
                event,
                fields,
                providers,
                models,
                handler,
            } => {
                ensure!(!*handler || node, "handler requires node_stdio");
                for selectors in [providers, models] {
                    ensure!(
                        selectors.len() <= MAX_SELECTORS
                            && selectors.iter().all(|s| !s.is_empty() && s.len() <= 256),
                        "invalid event selectors"
                    );
                }
                ensure!(
                    !fields.is_empty() && fields.len() <= MAX_SELECTORS,
                    "invalid event projection"
                );
                for field in fields {
                    ensure!(
                        matches!(
                            field.as_str(),
                            "count"
                                | "outcome.error"
                                | "outcome.empty_reply"
                                | "usage.input_tokens"
                                | "usage.cached_tokens"
                                | "usage.output_tokens"
                                | "usage.reasoning_tokens"
                                | "timings.ttft_ms"
                                | "timings.total_ms"
                                | "target.provider_id"
                                | "target.model_id"
                        ) || (field == "reported_model"
                            && required("observe.reported_model@1")
                            && *event == Event::Attempt),
                        "unknown or unapproved event field: {field}"
                    );
                }
            }
            Counter { from, sum } => {
                let (id, suffix) = from.split_once('.').unwrap_or((from, ""));
                let valid = match entries.get(id) {
                    Some(Transform { .. }) => {
                        matches!(suffix, "masked" | "restored") && sum == "count"
                    }
                    Some(Subscription { fields, .. }) => {
                        suffix.is_empty()
                            && fields.contains(sum)
                            && !sum.starts_with("target.")
                            && sum != "reported_model"
                    }
                    _ => false,
                };
                ensure!(valid, "invalid counter source: {from}/{sum}");
            }
            Ratio {
                numerator,
                denominator,
            } => ensure!(
                counter(numerator) && counter(denominator),
                "ratios require two registered counters"
            ),
            View { slot, cards } => {
                ensure!(
                    matches!(
                        slot,
                        UiSlot::PluginDetail | UiSlot::DashboardCard | UiSlot::QuotaWall
                    ) && views.insert(slot)
                        && m.ui.slots.contains(slot),
                    "invalid or duplicate view slot"
                );
                ensure!(
                    !cards.is_empty() && cards.len() <= MAX_SELECTORS,
                    "invalid card count"
                );
                for c in cards {
                    ensure!(
                        matches!(
                            entries.get(c.value.as_str()),
                            Some(Counter { .. } | Ratio { .. })
                        ) && !c.label.is_empty()
                            && c.label.len() <= 256
                            && c.translations.len() <= MAX_SELECTORS
                            && c.translations.values().all(|v| v.len() <= 256),
                        "invalid card binding"
                    );
                }
            }
            Action { effect, targets } => {
                let action =
                    m.ui.actions
                        .iter()
                        .find(|a| a.id == item.id)
                        .context("action must be declared in ui.actions")?;
                ensure!(
                    action.dangerous
                        && !action.requires_target_model
                        && action.binding.is_none()
                        && action.input_schema.is_none(),
                    "host effects require a dedicated dangerous action"
                );
                match effect {
                    Effect::Reset => ensure!(
                        !targets.is_empty()
                            && targets.len() <= MAX_REGISTRATIONS
                            && targets.iter().all(|id| counter(id)),
                        "reset requires own counters"
                    ),
                    Effect::ClearHealth => ensure!(
                        required("health.suggest@1") && targets.is_empty(),
                        "clear requires health grant"
                    ),
                }
            }
            State { version } => ensure!(
                node && *version > 0 && policies.insert(("state", "")),
                "invalid state registration"
            ),
            RouteHint { source, prefer } => ensure!(
                !source.is_empty()
                    && !prefer.is_empty()
                    && source != prefer
                    && policies.insert(("route", source.as_str())),
                "invalid route hint"
            ),
            ContextHint {
                model,
                window_tokens,
            } => ensure!(
                !model.is_empty()
                    && *window_tokens > 0
                    && policies.insert(("context", model.as_str())),
                "invalid context hint"
            ),
            Interval {
                seconds,
                fetch_json,
            } => {
                ensure!(
                    node && (MIN_INTERVAL_SECS..=DAY_SECS).contains(seconds)
                        && policies.insert(("interval", "")),
                    "invalid task interval"
                );
                if let Some(url) = fetch_json {
                    let origin = super::negotiation::origin(url, false)?;
                    ensure!(
                        required("service.read@1")
                            && url.len() <= 2048
                            && url::Url::parse(url)?.query().is_none()
                            && m.permissions
                                .upstream_origins
                                .iter()
                                .any(|s| super::negotiation::origin(s, true).ok().as_ref()
                                    == Some(&origin)),
                        "scheduled JSON reads require service.read@1 and a declared, query-free endpoint"
                    );
                }
            }
        }
    }
    Ok(())
}
