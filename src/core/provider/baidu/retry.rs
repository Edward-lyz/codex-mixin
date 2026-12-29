//! Baidu OneAPI transient-rejection specialization for `ProviderAdapter`.
//!
//! Only proven pre-execution 429 rate-limit rejections (`user_rate_limit` in a
//! structured error field) are eligible for a short local recovery retry.
//! Standard `Retry-After` parsing and JSON decoding run once in the transport
//! layer; this module only checks structured error fields and policy params.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::Value;

use super::super::adapter::{RejectionView, RetryAdvice, RetryAfterHint, RetryPolicySpec};
use super::super::types::{ProviderDefinition, ProviderModelSource};

const BASE_BACKOFF: Duration = Duration::from_millis(50);

pub(super) fn policy(def: &ProviderDefinition) -> RetryPolicySpec {
    if def.model_source != ProviderModelSource::BaiduOneApi
        && def.preset_id.as_deref() != Some("baidu-oneapi")
    {
        return RetryPolicySpec::default();
    }
    RetryPolicySpec {
        max_extra_posts: 2,
        window: Duration::from_millis(1_500),
    }
}

pub(super) fn classify(rejection: &RejectionView<'_>) -> RetryAdvice {
    if rejection.status != StatusCode::TOO_MANY_REQUESTS {
        return RetryAdvice::DoNotRetry;
    }
    let Some(value) = rejection.body_json else {
        return RetryAdvice::DoNotRetry;
    };
    let fields = error_fields(value);
    if fields.iter().any(|field| is_deterministic(field)) {
        return RetryAdvice::DoNotRetry;
    }
    if !fields.contains(&"user_rate_limit") {
        return RetryAdvice::DoNotRetry;
    }
    match rejection.retry_after {
        RetryAfterHint::Delay(delay) => {
            RetryAdvice::RetryAfter(delay.max(Duration::from_millis(10)))
        }
        RetryAfterHint::Missing => RetryAdvice::RetryAfter(BASE_BACKOFF),
        RetryAfterHint::Invalid => RetryAdvice::DoNotRetry,
    }
}

fn error_fields(value: &Value) -> Vec<&str> {
    let mut fields = Vec::new();
    for container in [Some(value), value.get("error")].into_iter().flatten() {
        for key in ["type", "code"] {
            if let Some(text) = container.get(key).and_then(Value::as_str) {
                fields.push(text);
            }
        }
    }
    fields
}

fn is_deterministic(field: &str) -> bool {
    let lower = field.to_ascii_lowercase();
    lower.starts_with("insufficient")
        || matches!(
            lower.as_str(),
            "budget_exhausted"
                | "quota_exceeded"
                | "invalid_request_error"
                | "request_too_large"
                | "payload_too_large"
                | "context_length_exceeded"
                | "authentication_error"
                | "permission_error"
                | "model_not_found"
                | "not_found_error"
        )
}
