use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc;

use crate::plugin::{HealthObserverSpec, HealthRecord, TurnTelemetry};
use crate::plugin_host::{
    LoadedPlugin, SHARED_SIDECAR_POOL, TargetTelemetryStats, build_declarative_health_update,
    record_redaction_counters, record_telemetry,
};

use super::health::HealthStore;

const TELEMETRY_QUEUE_CAPACITY: usize = 256;
const OBSERVER_RPC_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct TelemetryEvent {
    pub(super) turn: TurnTelemetry,
    pub(super) masked_delta: u64,
    pub(super) restored_delta: u64,
}

pub(super) struct TelemetryHub {
    tx: mpsc::Sender<TelemetryEvent>,
    dropped: Arc<AtomicU64>,
}

impl TelemetryHub {
    pub(super) fn spawn(
        root: PathBuf,
        declarative_observers: Vec<(String, HealthObserverSpec)>,
        sidecar_observers: Vec<LoadedPlugin>,
        health_store: Arc<HealthStore>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<TelemetryEvent>(TELEMETRY_QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                process_telemetry_event(
                    &root,
                    &declarative_observers,
                    &sidecar_observers,
                    &health_store,
                    event,
                )
                .await;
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

async fn process_telemetry_event(
    root: &Path,
    declarative_observers: &[(String, HealthObserverSpec)],
    sidecar_observers: &[LoadedPlugin],
    health_store: &Arc<HealthStore>,
    event: TelemetryEvent,
) {
    if let Some(stats) = persist_turn_telemetry(root, &event).await {
        apply_declarative_health(root, declarative_observers, health_store, &stats).await;
    }
    if !event.turn.provider_id.is_empty() && !sidecar_observers.is_empty() {
        notify_sidecar_observers(root, sidecar_observers, health_store, &event.turn).await;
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
    declarative_observers: &[(String, HealthObserverSpec)],
    health_store: &Arc<HealthStore>,
    stats: &TargetTelemetryStats,
) {
    let updates: Vec<HealthRecord> = declarative_observers
        .iter()
        .filter_map(|(plugin_id, spec)| {
            build_declarative_health_update(
                plugin_id,
                stats,
                spec.consecutive_failures_degraded,
                spec.slow_ttft_ms,
                spec.degraded_ttl_secs,
            )
        })
        .collect();
    if updates.is_empty() {
        return;
    }
    let root_clone = root.to_path_buf();
    let store_clone = Arc::clone(health_store);
    let _ = tokio::task::spawn_blocking(move || {
        store_clone.persist_and_apply(&root_clone, &updates);
    })
    .await;
}

async fn notify_sidecar_observers(
    root: &Path,
    sidecar_observers: &[LoadedPlugin],
    health_store: &Arc<HealthStore>,
    turn: &TurnTelemetry,
) {
    let payload = json!({ "turn": turn });
    for observer in sidecar_observers {
        let result = SHARED_SIDECAR_POOL
            .call_plugin_with_timeout(
                root,
                observer,
                "observer.on_turn_finished",
                payload.clone(),
                OBSERVER_RPC_TIMEOUT,
            )
            .await;
        match result {
            Ok(value) => {
                ingest_observer_health(root, health_store, &observer.manifest.id, value).await
            }
            Err(error) => tracing::debug!(
                plugin_id = %observer.manifest.id,
                error = %error,
                "sidecar observer telemetry call failed"
            ),
        }
    }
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
        store_clone.persist_and_apply(&root_clone, &updates);
    })
    .await;
}
