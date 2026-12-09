use axum::http::StatusCode;
use std::error::Error;

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("unauthorized")]
    Unauthorized,
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("request body is too large")]
    PayloadTooLarge,
    #[error("upstream error: {0}")]
    Upstream(String),
    #[error("{context} returned {status}: {body}")]
    UpstreamStatus {
        status: StatusCode,
        body: String,
        content_type: Option<axum::http::HeaderValue>,
        context: String,
        retry_at: Option<std::time::SystemTime>,
    },
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// An explicit billing-period failure, not a generic rate or resource limit.
/// Protocol adapters retain only this classification and optional reset; raw
/// provider error objects may contain account details and are not copied.
pub(crate) struct QuotaExhaustion {
    pub(crate) resets_at: Option<u64>,
}

impl QuotaExhaustion {
    pub(crate) fn from_error(error: &serde_json::Value) -> Option<Self> {
        let known_code = ["code", "type"]
            .iter()
            .filter_map(|field| error.get(field)?.as_str())
            .any(|code| {
                matches!(
                    code,
                    "insufficient_quota"
                        | "quota_exhausted"
                        | "billing_hard_limit_reached"
                        | "usage_limit_reached"
                )
            });
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .or_else(|| error.as_str());
        if !known_code && !message.is_some_and(Self::explicit_message) {
            return None;
        }
        let resets_at = ["resets_at", "reset_at"]
            .iter()
            .find_map(|key| error.get(key)?.as_u64())
            .or_else(|| {
                let secs = error.get("resets_in_seconds")?.as_u64()?;
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()?
                    .as_secs()
                    .checked_add(secs)
            });
        Some(Self { resets_at })
    }

    pub(crate) fn explicit_message(message: &str) -> bool {
        // Match a whole assertion, not instructions, negation, a model name,
        // or incidental mentions of quota in generic throttling errors.
        let message = message.trim().trim_end_matches('.');
        [
            "quota exhausted",
            "monthly quota exhausted",
            "monthly quota has been exhausted",
            "you have exhausted your monthly quota",
            "you have exhausted your quota for this billing period",
            "you exceeded your current quota, please check your plan and billing details",
            "\u{672c}\u{671f}\u{989d}\u{5ea6}\u{5df2}\u{7528}\u{5c3d}",
        ]
        .iter()
        .any(|known| message.eq_ignore_ascii_case(known))
    }
}

pub fn format_error_chain(error: &(dyn Error + 'static)) -> String {
    let mut chain = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        chain.push_str(": ");
        chain.push_str(&error.to_string());
        source = error.source();
    }
    chain
}
