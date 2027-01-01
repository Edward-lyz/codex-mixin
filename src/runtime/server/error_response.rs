use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::error::{
    ErrorReason, GatewayError, ModelUnavailable, TLS_CERTIFICATE_EVENT_MESSAGE, TLS_TRUST_HINT,
    UpstreamReported, record_diagnostic_event, tls_certificate_event, tls_trust_failure,
};
use crate::platform::{DesktopNotification, show_notification};
use crate::upstream::transport_log::{is_local_limit, is_subscription_reserve, safe_error_kind};

/// A broken interception proxy fails every upstream request, so the user is
/// told once per gateway process instead of once per request.
static TLS_TRUST_NOTIFIED: AtomicBool = AtomicBool::new(false);

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        // Both relay routes were considered before dispatch. Preserve the
        // selected cooldown for HTTP callers without exposing the WS error,
        // pin, response body or headers supplied by a relay.
        if let GatewayError::Other(inner) = &self
            && let Some(pause) = inner.downcast_ref::<crate::provider::tunnel::RelayPause>()
        {
            tracing::warn!(
                status = pause.status.as_u16(),
                seconds = pause.seconds,
                "community relay temporarily unavailable"
            );
            let message = ErrorReason::from_status(pause.status).describe(&pause.to_string());
            return (
                pause.status,
                [(header::RETRY_AFTER, pause.seconds.to_string())],
                axum::Json(json!({"error": {"message": message}})),
            )
                .into_response();
        }
        log_gateway_error(&self);
        let error = match self {
            GatewayError::UpstreamStatus {
                status,
                body,
                content_type,
                ..
            } => {
                let mut response = Response::new(Body::from(body));
                *response.status_mut() = status;
                if let Some(content_type) = content_type {
                    response
                        .headers_mut()
                        .insert(header::CONTENT_TYPE, content_type);
                }
                return response;
            }
            error => error,
        };
        let reason = ErrorReason::of(&error);
        let (status, message) = match error {
            GatewayError::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
            GatewayError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".to_owned()),
            GatewayError::Forbidden(message) => (StatusCode::FORBIDDEN, message),
            GatewayError::PayloadTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body is too large".to_owned(),
            ),
            GatewayError::Upstream(message) => (StatusCode::BAD_GATEWAY, message),
            GatewayError::UpstreamStatus { .. } => unreachable!("handled above"),
            GatewayError::Http(error) => (StatusCode::BAD_GATEWAY, error.to_string()),
            GatewayError::Other(inner) => {
                if let Some(ModelUnavailable(message)) = inner.downcast_ref() {
                    (StatusCode::BAD_REQUEST, message.clone())
                } else if let Some(UpstreamReported(message)) = inner.downcast_ref() {
                    (StatusCode::BAD_GATEWAY, message.clone())
                } else {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal server error".to_owned(),
                    )
                }
            }
            GatewayError::Io(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error".to_owned(),
            ),
            GatewayError::Json(error) => (StatusCode::BAD_REQUEST, error.to_string()),
        };
        // The original text stays in the message as its technical detail.
        let message = match reason {
            Some(reason) => reason.describe(&message),
            None => message,
        };
        (status, axum::Json(json!({"error": {"message": message}}))).into_response()
    }
}

fn log_gateway_error(error: &GatewayError) {
    report_typed_tls_failure(error);
    let error_kind = safe_error_kind(error);
    match error {
        GatewayError::Unauthorized => {}
        GatewayError::BadRequest(_)
        | GatewayError::Forbidden(_)
        | GatewayError::PayloadTooLarge
        | GatewayError::Json(_) => {
            tracing::warn!(error_kind, "gateway request rejected");
        }
        GatewayError::Upstream(_) | GatewayError::UpstreamStatus { .. } | GatewayError::Http(_) => {
            log_upstream_error(error, error_kind);
        }
        GatewayError::Other(inner) if inner.is::<ModelUnavailable>() => {
            tracing::warn!(error_kind, "gateway request rejected");
        }
        GatewayError::Other(inner) if inner.is::<UpstreamReported>() => {
            log_upstream_error(error, error_kind);
        }
        GatewayError::Io(_) | GatewayError::Other(_) => {
            tracing::error!(error_kind, "gateway request failed");
        }
    }
}

fn log_upstream_error(error: &GatewayError, error_kind: &'static str) {
    if is_subscription_reserve(error) {
        tracing::warn!(
            error_kind,
            "gateway reserved the last subscription allowance"
        );
    } else if is_local_limit(error) {
        tracing::warn!(error_kind, "gateway worker pool busy");
    } else {
        tracing::error!(error_kind, "gateway upstream request failed");
    }
}

fn report_typed_tls_failure(error: &GatewayError) {
    // Typed, never a substring match on free-form error text. Only an error
    // chain that still carries the rustls certificate rejection counts as a
    // handshake failure. `UpstreamStatus` is an ordinary HTTP response with a
    // status and a body, and `Upstream` carries rendered business messages
    // (a CLI that is not running, an account that is not signed in, a plugin
    // failure); neither can be a TLS failure, however their text reads.
    if matches!(
        error,
        GatewayError::Http(_) | GatewayError::Io(_) | GatewayError::Other(_)
    ) && tls_trust_failure(error)
    {
        report_tls_trust_failure();
    }
}

/// Reports the certificate failure without claiming its cause. The raw error
/// chain names the certificate but not whether a proxy re-signed it, so the
/// hint lists what to check instead of asserting an interception.
fn report_tls_trust_failure() {
    tracing::warn!(
        hint = TLS_TRUST_HINT,
        "upstream TLS certificate is not trusted; check the proxy policy and the upstream certificate"
    );
    // For people reading the log. Diagnostics do not parse this line.
    tracing::warn!(event = TLS_CERTIFICATE_EVENT_MESSAGE);
    // What doctor consumes: a structured record, so free-form log text that
    // quotes the same words can never be mistaken for this event.
    record_diagnostic_event(&tls_certificate_event());
    notify_tls_trust_failure_once();
}

/// Delivers the desktop notification off the request path: the helper blocks
/// on OS tooling, and the response must not wait for it.
fn notify_tls_trust_failure_once() {
    if TLS_TRUST_NOTIFIED.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        let notification = DesktopNotification {
            title: "Codex Mixin".to_owned(),
            subtitle: "Upstream TLS certificate is not trusted".to_owned(),
            body: TLS_TRUST_HINT.to_owned(),
        };
        if let Err(error) = show_notification(&notification) {
            tracing::debug!(
                error = %format!("{error:#}"),
                "upstream TLS trust notification could not be delivered"
            );
        }
    });
}
