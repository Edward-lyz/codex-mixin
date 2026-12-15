//! Each installation consumes its own bounded lane. Never send raw events to
//! a script: project the exact field set approved for this registration.
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::health::HealthStore;
use super::telemetry::{OBSERVER_RPC_TIMEOUT, TelemetryEvent};
use crate::plugin::extensions::{Event, Registration};
use crate::plugin::negotiation::HealthSuggestion;
use crate::plugin_host::{LoadedPlugin, SHARED_SIDECAR_POOL, extensions::Ledger, now_ms};

pub(super) async fn consume(
    root: &Path,
    plugin: &LoadedPlugin,
    store: &Arc<HealthStore>,
    mut rx: mpsc::Receiver<Arc<TelemetryEvent>>,
) {
    let timer = plugin
        .manifest
        .extensions
        .iter()
        .find_map(|e| match e.kind {
            Registration::Interval { seconds, .. } => {
                Some((e.id.clone(), Duration::from_secs(seconds)))
            }
            _ => None,
        });
    let mut tick = timer.as_ref().map(|(_, period)| {
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + *period, *period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker
    });
    loop {
        let result = tokio::select! {
            event=rx.recv()=>{
                let Some(event)=event else {break};
                record(root,plugin,store,event).await
            }
            _=async {if let Some(timer)=&mut tick {timer.tick().await;}}, if tick.is_some()=>{
                let Some((id,_))=&timer else{break};
                dispatch(root,plugin,store,"extension.tick",json!({"id":id}),None).await
            }
        };
        if let Err(error) = result {
            tracing::warn!(plugin_id=%plugin.manifest.id, error=%error,"extension event not committed");
            let root = root.to_path_buf();
            let id = plugin.manifest.id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                crate::plugin_host::store::record_lifecycle(&root, &id, "extension_error")
            })
            .await;
        }
    }
}

fn field(event: &TelemetryEvent, name: &str) -> Value {
    let t = &event.turn;
    match name {
        "count" => json!(1),
        "usage.input_tokens" if event.input_usage_present => json!(t.input_tokens),
        "usage.cached_tokens" if event.cached_usage_present => json!(t.cached_tokens),
        "usage.output_tokens" => json!(t.output_tokens),
        "usage.reasoning_tokens" => json!(t.reasoning_tokens),
        "outcome.error" => json!(u64::from(t.error.is_some())),
        "outcome.empty_reply" => json!(u64::from(t.empty_reply)),
        "timings.ttft_ms" => json!(t.ttft_ms),
        "timings.total_ms" => json!(t.total_ms),
        "reported_model" => json!(t.reported_model),
        "target.provider_id" => json!(t.provider_id),
        "target.model_id" => json!(t.upstream_model_id),
        _ => Value::Null,
    }
}

async fn record(
    root: &Path,
    plugin: &LoadedPlugin,
    store: &Arc<HealthStore>,
    event: Arc<TelemetryEvent>,
) -> anyhow::Result<()> {
    let mut values = BTreeMap::new();
    let mut handlers = Vec::new();
    let mut missing = false;
    let mut eligible = false;
    let mut matched = false;
    for e in &plugin.manifest.extensions {
        match &e.kind {
            Registration::Transform { rule } if !event.turn_only && !event.subscription_only => {
                eligible = true;
                let mut counts = (0u64, 0u64);
                for ((owner, id), (masked, restored)) in &event.redactions {
                    if owner == &plugin.manifest.id && (rule == "*" || rule == id) {
                        counts.0 = counts.0.saturating_add(*masked);
                        counts.1 = counts.1.saturating_add(*restored);
                    }
                }
                matched |= counts.0 != 0;
                values.insert(format!("{}.masked", e.id), json!({"count":counts.0}));
                values.insert(format!("{}.restored", e.id), json!({"count":counts.1}));
            }
            Registration::Subscription {
                event: kind,
                fields,
                providers,
                models,
                handler,
            } if (*kind == Event::Turn) == event.turn_only
                && (providers.is_empty() || providers.contains(&event.turn.provider_id))
                && (models.is_empty() || models.contains(&event.turn.upstream_model_id)) =>
            {
                eligible = true;
                let mut projected = json!({});
                for key in fields {
                    projected[key] = field(&event, key);
                }
                if fields.iter().any(|k| projected[k].is_null()) {
                    missing = true;
                }
                // Cache rates require paired samples. Missing TTFT or a reported
                // model must not suppress independent failure/count facts.
                if projected.get("usage.cached_tokens").is_some()
                    && projected.get("usage.input_tokens").is_some()
                    && !event.usage_present
                {
                    projected["usage.input_tokens"] = Value::Null;
                    projected["usage.cached_tokens"] = Value::Null;
                }
                if *handler {
                    handlers.push(e.id.as_str());
                }
                values.insert(e.id.clone(), projected);
            }
            _ => {}
        }
    }
    if !eligible {
        return Ok(());
    }
    if plugin.allows("metrics.own@1") {
        let mut increments = Vec::new();
        for item in &plugin.manifest.extensions {
            if let Registration::Counter { from, sum } = &item.kind
                && let Some(amount) = values
                    .get(from)
                    .and_then(|v| v.get(sum))
                    .and_then(Value::as_u64)
            {
                increments.push((item.id.clone(), amount));
            }
        }
        let started = event.started_ms;
        let (root, p) = (root.to_path_buf(), plugin.clone());
        tokio::task::spawn_blocking(move || {
            let _guard = p.effect_guard(&root)?;
            let mut ledger = Ledger::load(&root, &p)?;
            for (id, amount) in increments {
                if ledger
                    .reset_ms
                    .get(&id)
                    .is_some_and(|reset| started <= *reset)
                {
                    continue;
                }
                let n = ledger.counters.entry(id).or_default();
                *n = n.saturating_add(amount);
            }
            ledger.finalized = ledger.finalized.saturating_add(1);
            ledger.matched = ledger.matched.saturating_add(u64::from(matched));
            ledger.missing = ledger.missing.saturating_add(u64::from(missing));
            ledger.updated_ms = now_ms();
            ledger.save(&root, &p)
        })
        .await??;
    }
    let method = if event.turn_only {
        "extension.turn"
    } else {
        "extension.attempt"
    };
    for id in handlers {
        dispatch(
            root,
            plugin,
            store,
            method,
            json!({"id":id,"fields":values[id]}),
            Some(&event),
        )
        .await?;
    }
    Ok(())
}

async fn dispatch(
    root: &Path,
    plugin: &LoadedPlugin,
    store: &Arc<HealthStore>,
    method: &str,
    mut input: Value,
    event: Option<&TelemetryEvent>,
) -> anyhow::Result<()> {
    let operation = uuid::Uuid::new_v4().to_string();
    input["operation_id"] = json!(operation);
    if method == "extension.tick"
        && let Some(endpoint) = plugin
            .manifest
            .extensions
            .iter()
            .find_map(|e| match &e.kind {
                Registration::Interval { fetch_json, .. } => fetch_json.as_deref(),
                _ => None,
            })
    {
        input["snapshot"] =
            crate::plugin_host::extensions::service_snapshot(root, plugin, endpoint).await?;
    }
    if let Some(version) = plugin
        .manifest
        .extensions
        .iter()
        .find_map(|e| match e.kind {
            Registration::State { version } => Some(version),
            _ => None,
        })
    {
        let (root, p) = (root.to_path_buf(), plugin.clone());
        let ledger = tokio::task::spawn_blocking(move || Ledger::load(&root, &p)).await??;
        input["state"] = json!({"revision":ledger.revision,"version":ledger.version,"target_version":version,"value":ledger.state});
    }
    let response = SHARED_SIDECAR_POOL
        .call_plugin_with_timeout(root, plugin, method, input, OBSERVER_RPC_TIMEOUT)
        .await?;
    let suggestion = if let Some(raw) = response.get("health_suggestion").filter(|s| !s.is_null()) {
        plugin.activation()?.permits("health.suggest@1")?;
        let turn = &event.context("tasks cannot suggest model health")?.turn;
        Some(
            serde_json::from_value::<HealthSuggestion>(raw.clone())?
                .bind(
                    &plugin.manifest.id,
                    &turn.provider_id,
                    &turn.upstream_model_id,
                    now_ms(),
                )
                .context("invalid health suggestion")?,
        )
    } else {
        None
    };
    if suggestion.is_none() && response.get("state_update").is_none() {
        return Ok(());
    }
    let (root, p, store) = (root.to_path_buf(), plugin.clone(), Arc::clone(store));
    tokio::task::spawn_blocking(move || {
        let _guard = p.effect_guard(&root)?;
        if let Some(update) = response.get("state_update") {
            anyhow::ensure!(
                update["operation_id"] == operation,
                "mismatched state operation"
            );
            let mut ledger = Ledger::load(&root, &p)?;
            ledger.change_state(&p, update)?;
            ledger.save(&root, &p)?;
        }
        if let Some(record) = suggestion {
            store.persist_and_apply(&root, &[record]);
        }
        Ok::<_, anyhow::Error>(())
    })
    .await?
}
