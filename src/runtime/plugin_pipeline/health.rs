use std::collections::HashMap;
use std::path::Path;
use std::sync::RwLock;

use crate::plugin::{HealthRecord, HealthStatus};
use crate::plugin_host::{load_health_records, now_ms, upsert_health_records};

#[derive(Default)]
pub struct HealthStore {
    records: RwLock<HashMap<(String, String, String), HealthRecord>>,
}

impl HealthStore {
    pub fn load_from_dir(root: &Path) -> Self {
        let store = Self::default();
        store.reload_from_dir(root);
        store
    }

    pub fn reload_from_dir(&self, root: &Path) {
        let Ok(records) = load_health_records(root) else {
            return;
        };
        let Ok(mut map) = self.records.write() else {
            return;
        };
        map.clear();
        let now = now_ms();
        for record in records {
            if record.expires_at_ms != 0 && record.expires_at_ms <= now {
                continue;
            }
            let key = (
                record.provider_id.clone(),
                record.model_id.clone(),
                record.plugin_id.clone(),
            );
            let replace = map
                .get(&key)
                .is_none_or(|existing| record.updated_at_ms >= existing.updated_at_ms);
            if replace {
                map.insert(key, record);
            }
        }
    }

    pub fn apply_in_memory(&self, incoming: &[HealthRecord]) {
        if incoming.is_empty() {
            return;
        }
        let Ok(mut map) = self.records.write() else {
            return;
        };
        let now = now_ms();
        for record in incoming {
            if record.expires_at_ms != 0 && record.expires_at_ms <= now {
                continue;
            }
            let key = (
                record.provider_id.clone(),
                record.model_id.clone(),
                record.plugin_id.clone(),
            );
            let replace = map.get(&key).is_none_or(|existing| {
                // A recovery only supersedes reports by the same observer.
                record.updated_at_ms >= existing.updated_at_ms
            });
            if replace {
                map.insert(key, record.clone());
            }
        }
    }

    pub fn persist_and_apply(&self, root: &Path, incoming: &[HealthRecord]) {
        self.apply_in_memory(incoming);
        if let Err(error) = upsert_health_records(root, incoming) {
            tracing::warn!(error = %error, "failed to persist plugin health records");
        }
    }

    pub fn status_for(&self, provider_id: &str, model_id: &str) -> Option<HealthRecord> {
        let map = self.records.read().ok()?;
        let now = now_ms();
        map.values()
            .filter(|r| {
                r.provider_id == provider_id
                    && r.model_id == model_id
                    && (r.expires_at_ms == 0 || r.expires_at_ms > now)
            })
            .max_by_key(|r| {
                (
                    r.status.should_deprioritize(),
                    r.updated_at_ms,
                    &r.plugin_id,
                )
            })
            .cloned()
    }

    pub fn is_deprioritized(&self, provider_id: &str, model_id: &str) -> bool {
        self.status_for(provider_id, model_id)
            .is_some_and(|record| record.status.should_deprioritize())
    }

    pub fn snapshot(&self) -> Vec<HealthRecord> {
        let Ok(map) = self.records.read() else {
            return Vec::new();
        };
        let now = now_ms();
        let mut out: Vec<HealthRecord> = map
            .values()
            .filter(|record| record.expires_at_ms == 0 || record.expires_at_ms > now)
            .cloned()
            .collect();
        out.sort_by_key(|record| std::cmp::Reverse(record.updated_at_ms));
        out
    }

    pub fn healthy_status_count(&self) -> usize {
        self.snapshot()
            .iter()
            .filter(|record| record.status == HealthStatus::Healthy)
            .count()
    }
}
