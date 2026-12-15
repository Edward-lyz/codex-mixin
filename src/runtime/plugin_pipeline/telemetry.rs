use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc;

use crate::plugin::{HealthObserverSpec, HealthRecord, TurnTelemetry};
use crate::plugin_host::{
    LoadedPlugin, SHARED_SIDECAR_POOL, TargetTelemetryStats, build_declarative_health_update,
    now_ms, record_redaction_counters, record_telemetry,
};

use super::health::HealthStore;

const TELEMETRY_QUEUE_CAPACITY: usize = 256;
pub(super) const OBSERVER_RPC_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct TelemetryEvent {
    pub(super) subscription_only: bool,
    pub(super) redactions: std::collections::BTreeMap<(String, String), (u64, u64)>,
    pub(super) usage_present: bool,
    pub(super) input_usage_present: bool,
    pub(super) cached_usage_present: bool,
    pub(super) turn_only: bool,
    pub(super) started_ms: u64,
    pub(super) turn: TurnTelemetry,
    pub(super) masked_delta: u64,
    pub(super) restored_delta: u64,
}

impl TelemetryEvent {
    pub(super) fn failure(
        provider: &str,
        model: &str,
        status: Option<u16>,
        turn_only: bool,
    ) -> Self {
        let started_ms = now_ms();
        Self {
            started_ms,
            turn_only,
            subscription_only: true,
            redactions: Default::default(),
            masked_delta: 0,
            restored_delta: 0,
            input_usage_present: false,
            cached_usage_present: false,
            usage_present: false,
            turn: TurnTelemetry {
                timestamp_ms: started_ms,
                provider_id: provider.to_owned(),
                upstream_model_id: model.to_owned(),
                http_status: status,
                error: Some(
                    if turn_only {
                        "turn_failed"
                    } else {
                        "upstream_retry"
                    }
                    .into(),
                ),
                ..Default::default()
            },
        }
    }
}

pub(super) struct TelemetryHub {
    tx: mpsc::Sender<TelemetryEvent>,
    dropped: Arc<AtomicU64>,
}

impl TelemetryHub {
    pub(super) fn spawn(
        root: PathBuf,
        declarative_observers: Vec<(LoadedPlugin, HealthObserverSpec)>,
        sidecar_observers: Vec<LoadedPlugin>,
        extensions: Vec<LoadedPlugin>,
        health_store: Arc<HealthStore>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<TelemetryEvent>(TELEMETRY_QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let subscriptions: Vec<_> = extensions
            .into_iter()
            .map(|plugin| {
                let (tx, rx) = mpsc::channel(TELEMETRY_QUEUE_CAPACITY);
                let (root, store) = (root.clone(), Arc::clone(&health_store));
                tokio::spawn(async move {
                    super::extensions::consume(&root, &plugin, &store, rx).await;
                });
                tx
            })
            .collect();
        let lanes: Vec<_> = sidecar_observers
            .into_iter()
            .map(|observer| {
                let (root, store) = (root.clone(), Arc::clone(&health_store));
                let id = observer.manifest.id.clone();
                let (tx, mut rx) = mpsc::channel::<Arc<TurnTelemetry>>(TELEMETRY_QUEUE_CAPACITY);
                tokio::spawn(async move {
                    while let Some(turn) = rx.recv().await {
                        notify_one_observer(&root, &observer, &store, &turn).await;
                    }
                });
                (id, tx)
            })
            .collect();
        let counts = Arc::clone(&dropped);
        tokio::spawn(async move {
            let mut last_saved = 0;
            while let Some(event) = rx.recv().await {
                let event = Arc::new(event);
                for subscriber in &subscriptions {
                    if subscriber.try_send(Arc::clone(&event)).is_err() {
                        counts.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if !event.turn_only
                    && !event.subscription_only
                    && let Some(stats) = persist_turn_telemetry(&root, &event).await
                {
                    apply_declarative_health(&root, &declarative_observers, &health_store, &stats)
                        .await;
                }
                if !event.turn_only
                    && !event.subscription_only
                    && !event.turn.provider_id.is_empty()
                    && !lanes.is_empty()
                {
                    let turn = Arc::new(event.turn.clone());
                    for (id, lane) in &lanes {
                        if lane.try_send(Arc::clone(&turn)).is_err() {
                            counts.fetch_add(1, Ordering::Relaxed);
                            tracing::debug!(plugin_id=%id,"observer lane dropped turn");
                        }
                    }
                }
                let total = counts.load(Ordering::Relaxed);
                if total != last_saved {
                    let (root, delta) = (root.clone(), total.saturating_sub(last_saved));
                    if tokio::task::spawn_blocking(move || {
                        crate::plugin_host::store::add_observer_drops(&root, delta)
                    })
                    .await
                    .is_ok_and(|r| r.is_ok())
                    {
                        last_saved = total;
                    }
                }
            }
        });
        Self { tx, dropped }
    }

    pub(super) fn emit(&self, event: TelemetryEvent) {
        if self.tx.try_send(event).is_err() {
            let count = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if count == 1 || count.is_multiple_of(100) {
                tracing::warn!(
                    dropped = count,
                    "plugin telemetry queue full; dropping summary to protect hot path"
                );
            }
        }
    }
}

async fn persist_turn_telemetry(
    root: &Path,
    event: &TelemetryEvent,
) -> Option<TargetTelemetryStats> {
    let root_owned = root.to_path_buf();
    let turn = event.turn.clone();
    let masked = event.masked_delta;
    let restored = event.restored_delta;
    let recorded = tokio::task::spawn_blocking(move || {
        let _lock = crate::plugin_host::lock_state(&root_owned)?;
        if turn.provider_id.is_empty() {
            record_redaction_counters(&root_owned, masked, restored)?;
            Ok(None)
        } else {
            record_telemetry(&root_owned, &turn, masked, restored).map(Some)
        }
    })
    .await;
    match recorded {
        Ok(Ok(stats)) => stats,
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "failed to record plugin telemetry");
            None
        }
        Err(error) => {
            tracing::warn!(error = %error, "telemetry worker join error");
            None
        }
    }
}

async fn apply_declarative_health(
    root: &Path,
    declarative_observers: &[(LoadedPlugin, HealthObserverSpec)],
    health_store: &Arc<HealthStore>,
    stats: &TargetTelemetryStats,
) {
    let updates: Vec<_> = declarative_observers
        .iter()
        .filter_map(|(plugin, spec)| {
            use crate::plugin::extensions::{Registration,Event};
            if !plugin.manifest.extensions.is_empty() && !plugin.manifest.extensions.iter().any(|e| matches!(&e.kind,
                Registration::Subscription{event:Event::Attempt,providers,models,fields,..}
                if (providers.is_empty() || providers.contains(&stats.provider_id))
                    && (models.is_empty() || models.contains(&stats.model_id))
                    && ["outcome.error","timings.ttft_ms"].iter().all(|f| fields.iter().any(|k|k==f)))) {
                return None;
            }
            build_declarative_health_update(
                &plugin.manifest.id,
                stats,
                spec.consecutive_failures_degraded,
                spec.slow_ttft_ms,
                spec.degraded_ttl_secs,
            ).map(|record|(record,plugin.record.activation.clone()))
        })
        .collect();
    if updates.is_empty() {
        return;
    }
    let root_clone = root.to_path_buf();
    let store_clone = Arc::clone(health_store);
    let _ = tokio::task::spawn_blocking(move || {
        let _lock = crate::plugin_host::lock_state(&root_clone)?;
        let state = crate::plugin_host::load_state(&root_clone)?;
        let updates: Vec<_> = updates
            .into_iter()
            .filter_map(|(r, activation)| {
                state
                    .plugins
                    .get(&r.plugin_id)
                    .is_some_and(|p| p.enabled && p.activation == activation)
                    .then_some(r)
            })
            .collect();
        store_clone.persist_and_apply(&root_clone, &updates);
        Ok::<_, anyhow::Error>(())
    })
    .await;
}

async fn notify_one_observer(
    root: &Path,
    observer: &LoadedPlugin,
    health_store: &Arc<HealthStore>,
    turn: &TurnTelemetry,
) {
    if observer.manifest.schema_version == 2 {
        notify_negotiated_observer(root, health_store, observer, turn).await;
        return;
    }
    let result = SHARED_SIDECAR_POOL
        .call_plugin_with_timeout(
            root,
            observer,
            "observer.on_turn_finished",
            json!({"turn":turn}),
            OBSERVER_RPC_TIMEOUT,
        )
        .await;
    match result {
        Ok(value) => ingest_observer_health(root, health_store, &observer.manifest.id, value).await,
        Err(error) => {
            tracing::debug!(plugin_id=%observer.manifest.id,error=%error,"sidecar observer telemetry call failed")
        }
    }
}

async fn notify_negotiated_observer(
    root: &Path,
    store: &Arc<HealthStore>,
    observer: &LoadedPlugin,
    turn: &TurnTelemetry,
) {
    let payload = json!({"event_id":uuid::Uuid::new_v4().to_string(),
        "target":{"provider_id":turn.provider_id,"model_id":turn.upstream_model_id},
        "outcome":{"ok":turn.error.is_none(),"empty_reply":turn.empty_reply,"http_status":turn.http_status},
        "timings":{"ttft_ms":turn.ttft_ms,"total_ms":turn.total_ms},
        "usage":{"input_tokens":turn.input_tokens,"output_tokens":turn.output_tokens,"cached_tokens":turn.cached_tokens,"reasoning_tokens":turn.reasoning_tokens}});
    let Ok(raw) = SHARED_SIDECAR_POOL
        .call_plugin_with_timeout(
            root,
            observer,
            "observer.on_turn_finished",
            payload,
            OBSERVER_RPC_TIMEOUT,
        )
        .await
    else {
        return;
    };
    let Some(suggestion) = raw.get("health_suggestion").cloned() else {
        return;
    };
    let Ok(s) = serde_json::from_value::<crate::plugin::negotiation::HealthSuggestion>(suggestion)
    else {
        return;
    };
    let Some(record) = s.bind(
        &observer.manifest.id,
        &turn.provider_id,
        &turn.upstream_model_id,
        now_ms(),
    ) else {
        return;
    };
    let (observer, root, store) = (observer.clone(), root.to_path_buf(), Arc::clone(store));
    let _ = tokio::task::spawn_blocking(move || {
        let _lock = crate::plugin_host::lock_state(&root)?;
        observer.check_current(&root)?;
        store.persist_and_apply(&root, &[record]);
        Ok::<_, anyhow::Error>(())
    })
    .await;
}

async fn ingest_observer_health(
    root: &Path,
    health_store: &Arc<HealthStore>,
    plugin_id: &str,
    value: serde_json::Value,
) {
    let Some(raw_updates) = value.get("health_updates").cloned() else {
        return;
    };
    let Ok(mut updates) = serde_json::from_value::<Vec<HealthRecord>>(raw_updates) else {
        return;
    };
    if updates.is_empty() {
        return;
    }
    for item in &mut updates {
        item.plugin_id = plugin_id.to_owned();
    }
    let root_clone = root.to_path_buf();
    let store_clone = Arc::clone(health_store);
    let _ = tokio::task::spawn_blocking(move || {
        let _lock = crate::plugin_host::lock_state(&root_clone)?;
        let state = crate::plugin_host::load_state(&root_clone)?;
        updates.retain(|r| {
            state
                .plugins
                .get(&r.plugin_id)
                .is_some_and(|p| p.enabled && p.activation.is_none())
        });
        store_clone.persist_and_apply(&root_clone, &updates);
        Ok::<_, anyhow::Error>(())
    })
    .await;
}
