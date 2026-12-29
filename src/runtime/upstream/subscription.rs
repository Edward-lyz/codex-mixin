//! Admission for native subscriptions. No model-name or protocol guessing:
//! only the transports holding the selected account's login call this code.

use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::HeaderValue;
use ring::digest::Digest;
use tokio::sync::OnceCell;

use super::UpstreamAccess;
use crate::error::GatewayError;
use crate::provider::{SUBSCRIPTION_RESERVE_PERCENT, SubscriptionWindow};

// Match the remote quota cache cadence. A slow or unavailable quota service
// must not consume the model request's whole time budget.
pub(super) const REFRESH: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const RESERVE_CONTEXT: &str = "official subscription quota reserve";

pub(super) struct Probe {
    owner: Digest,
    result: OnceCell<(Instant, Vec<SubscriptionWindow>)>,
}

pub(crate) fn reserve_message() -> String {
    crate::error::ErrorReason::QuotaExhausted.describe(&format!(
        "Mixin reserves the last {SUBSCRIPTION_RESERVE_PERCENT}% of the official subscription."
    ))
}

pub(super) fn exhausted() -> GatewayError {
    GatewayError::UpstreamStatus {
        status: reqwest::StatusCode::TOO_MANY_REQUESTS,
        body: serde_json::json!({"error": {
            "code": "insufficient_quota",
            "message": reserve_message()
        }})
        .to_string(),
        content_type: Some(HeaderValue::from_static("application/json")),
        context: RESERVE_CONTEXT.into(),
    }
}

impl UpstreamAccess {
    pub(super) async fn check_subscription(
        &self,
        provider_id: &str,
        owner: Digest,
        model: Option<&str>,
        read: impl Future<Output = anyhow::Result<Vec<SubscriptionWindow>>>,
    ) -> Result<(), GatewayError> {
        // One entry per configured provider in this gateway generation. A
        // login change replaces the entry, even for an account-less login.
        let probe = {
            let mut probes = self.subscription_probes.lock().await;
            let slot = probes.entry(provider_id.to_owned());
            let fresh = || {
                Arc::new(Probe {
                    owner,
                    result: OnceCell::new(),
                })
            };
            let current = slot.or_insert_with(fresh);
            if current.owner.as_ref() != owner.as_ref()
                || current
                    .result
                    .get()
                    .is_some_and(|(at, _)| at.elapsed() >= REFRESH)
            {
                *current = fresh();
            }
            current.clone()
        };
        let (_, windows) = probe
            .result
            .get_or_init(|| async {
                let windows = match tokio::time::timeout(PROBE_TIMEOUT, read).await {
                    Ok(Ok(windows)) => windows,
                    _ => {
                        tracing::debug!(
                            provider_id,
                            "subscription quota unavailable; allowing request"
                        );
                        Vec::new()
                    }
                };
                (Instant::now(), windows)
            })
            .await;
        let now = chrono::Utc::now().timestamp();
        if windows.iter().any(|window| {
            window.remaining_percent <= SUBSCRIPTION_RESERVE_PERCENT
                && window.reset_at.is_none_or(|reset| reset > now)
                && window.model_prefixes.is_none_or(|prefixes| {
                    model.is_some_and(|model| {
                        prefixes.iter().any(|prefix| model.starts_with(prefix))
                    })
                })
        }) {
            return Err(exhausted());
        }
        Ok(())
    }
}
