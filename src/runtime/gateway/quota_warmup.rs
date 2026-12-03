use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use chrono::Local;
use reqwest::header::HeaderMap;
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::{
    GatewayExecutor, ProviderResponseRequest, stream_provider_response,
    warmup::{WarmupTerminal, consume_warmup_stream},
};
use crate::provider::{ProviderDefinition, ProviderRuntime};

#[derive(Clone, Debug, Serialize)]
pub(crate) struct QuotaWarmupStatus {
    provider_id: String,
    local_slot: String,
    model: String,
    attempted_at_ms: i64,
    state: String,
    error: Option<String>,
}

fn open_schedule(path: &Path) -> anyhow::Result<Connection> {
    let parent = path.parent().context("quota warmup path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    crate::platform::set_owner_only_mode_on(&file)?;
    let connection = Connection::open(path)?;
    connection.busy_timeout(crate::usage::PERSIST_BUSY_TIMEOUT)?;
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS quota_warmup (
            provider_id TEXT NOT NULL,
            local_slot TEXT NOT NULL,
            model TEXT NOT NULL,
            attempted_at_ms INTEGER NOT NULL,
            state TEXT NOT NULL,
            error TEXT,
            PRIMARY KEY (provider_id, local_slot)
        )",
    )?;
    Ok(connection)
}

impl GatewayExecutor {
    fn quota_warmup_path(&self) -> PathBuf {
        crate::config::stored_config_path().with_file_name("quota-warmup.sqlite")
    }

    pub(crate) async fn quota_warmup_snapshot(&self) -> anyhow::Result<Vec<QuotaWarmupStatus>> {
        let path = self.quota_warmup_path();
        tokio::task::spawn_blocking(move || {
            if !path.exists() {
                return Ok(Vec::new());
            }
            let connection = open_schedule(&path)?;
            let mut statement = connection.prepare(
                "SELECT provider_id, local_slot, model, attempted_at_ms, state, error
                 FROM quota_warmup ORDER BY attempted_at_ms DESC LIMIT 100",
            )?;
            Ok(statement
                .query_map([], |row| {
                    Ok(QuotaWarmupStatus {
                        provider_id: row.get(0)?,
                        local_slot: row.get(1)?,
                        model: row.get(2)?,
                        attempted_at_ms: row.get(3)?,
                        state: row.get(4)?,
                        error: row.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await?
    }

    pub(crate) async fn run_quota_warmup(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let mut timer = tokio::time::interval(Duration::from_secs(15));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut jobs = JoinSet::new();
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                result = jobs.join_next(), if !jobs.is_empty() => {
                    if let Some(Err(error)) = result {
                        tracing::warn!(%error, "quota warmup task failed");
                    }
                }
                _ = timer.tick() => self.spawn_due_quota_warmup(&mut jobs, &shutdown),
            }
        }
        while let Some(result) = jobs.join_next().await {
            if let Err(error) = result {
                tracing::warn!(%error, "quota warmup task failed during shutdown");
            }
        }
    }

    fn spawn_due_quota_warmup(
        self: &Arc<Self>,
        jobs: &mut JoinSet<()>,
        shutdown: &watch::Receiver<bool>,
    ) {
        if *shutdown.borrow() {
            return;
        }
        let now = Local::now();
        let time = now.format("%H:%M").to_string();
        let slot = now.format("%Y-%m-%dT%H:%M").to_string();
        for definition in self
            .providers
            .providers()
            .iter()
            .map(ProviderRuntime::definition)
        {
            let Some(policy) = definition
                .quota_warmup_policy()
                .filter(|policy| definition.enabled && policy.enabled)
            else {
                continue;
            };
            if !policy.local_times.contains(&time) {
                continue;
            }
            let executor = self.clone();
            let definition = definition.clone();
            let slot = slot.clone();
            let mut shutdown = shutdown.clone();
            jobs.spawn(async move {
                if *shutdown.borrow() {
                    return;
                }
                if let Err(error) = executor
                    .execute_quota_warmup(&definition, &slot, &mut shutdown)
                    .await
                {
                    tracing::warn!(
                        provider_id = %definition.id,
                        error = %crate::provider::redact_provider_error(&definition, &format!("{error:#}")),
                        "quota warmup failed"
                    );
                }
            });
        }
    }

    async fn execute_quota_warmup(
        &self,
        definition: &ProviderDefinition,
        slot: &str,
        shutdown: &mut watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let policy = definition
            .quota_warmup_policy()
            .context("quota warmup policy missing")?;
        let model = policy
            .model
            .as_deref()
            .context("quota warmup model missing")?;
        anyhow::ensure!(
            definition.selects_model(model),
            "quota warmup model is no longer selected"
        );
        let path = self.quota_warmup_path();
        let provider_id = definition.id.clone();
        let slot_owned = slot.to_owned();
        let model_owned = model.to_owned();
        // Claim before sending. A lost response or process restart keeps the
        // slot occupied because a paid request may already have reached OpenAI.
        let claimed = tokio::task::spawn_blocking(move || {
            let connection = open_schedule(&path)?;
            let inserted = connection.execute(
                "INSERT OR IGNORE INTO quota_warmup
                 (provider_id, local_slot, model, attempted_at_ms, state)
                 VALUES (?1, ?2, ?3, ?4, 'attempting')",
                params![
                    provider_id,
                    slot_owned,
                    model_owned,
                    Local::now().timestamp_millis()
                ],
            )?;
            connection.execute(
                "DELETE FROM quota_warmup WHERE attempted_at_ms < ?1",
                [Local::now().timestamp_millis() - 14 * 86_400_000],
            )?;
            Ok::<_, anyhow::Error>(inserted == 1)
        })
        .await??;
        if !claimed {
            return Ok(());
        }
        let mut body = json!({
            "model": model,
            "instructions": "Reply with OK only.",
            "input": [{"role":"user","content":[{"type":"input_text","text":"OK"}]}],
            "stream": true,
            "store": false
        });
        let catalog_slug = crate::provider::catalog_model_slug(model, &definition.id);
        let headers = HeaderMap::new();
        let request = tokio::time::timeout(self.config.request_timeout, async {
            let stream = if self
                .config
                .default_openai_provider
                .as_ref()
                .is_some_and(|provider| provider.id == definition.id)
            {
                let endpoint = self.default_responses_endpoint()?;
                self.stream_official(&endpoint, model, &headers, body.clone())
                    .await?
                    .0
            } else {
                stream_provider_response(
                    self,
                    ProviderResponseRequest {
                        body: &mut body,
                        catalog_slug: &catalog_slug,
                        provider_id: &definition.id,
                        upstream_model_id: model,
                        routing: None,
                        downstream_model: Some(&catalog_slug),
                        headers: &headers,
                        native_messages: None,
                        authorized_control_plane: true,
                    },
                )
                .await?
            };
            Ok::<_, crate::error::GatewayError>(consume_warmup_stream(stream).await)
        });
        let response = tokio::select! {
            biased;
            _ = shutdown.changed() => None,
            result = request => Some(result),
        };
        let (state, error) = match response {
            Some(Ok(Ok(summary))) => match summary.terminal {
                WarmupTerminal::Completed => ("completed", None),
                WarmupTerminal::Failed(error) => (
                    "failed",
                    Some(crate::provider::redact_provider_error(definition, &error)),
                ),
            },
            Some(Ok(Err(error))) => (
                "failed",
                Some(crate::provider::redact_provider_error(
                    definition,
                    &error.to_string(),
                )),
            ),
            Some(Err(_)) => ("timed_out", Some("Quota warmup timed out".to_owned())),
            None => (
                "cancelled",
                Some("Gateway stopped during quota warmup".to_owned()),
            ),
        };
        let failure = error.clone();
        let path = self.quota_warmup_path();
        let provider_id = definition.id.clone();
        let slot = slot.to_owned();
        tokio::task::spawn_blocking(move || {
            let connection = open_schedule(&path)?;
            connection.execute(
                "UPDATE quota_warmup SET state = ?1, error = ?2
                 WHERE provider_id = ?3 AND local_slot = ?4",
                params![state, error, provider_id, slot],
            )?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        if let Some(error) = failure {
            anyhow::bail!(error);
        }
        Ok(())
    }
}
