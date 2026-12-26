use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::error::{
    GatewayError, TLS_CERTIFICATE_EVENT, TLS_TRUST_HINT, format_error_chain, is_tls_trust_failure,
    tls_trust_failure,
};
use crate::platform::{DesktopNotification, show_notification};

/// A broken interception proxy fails every upstream request, so the user is
/// told once per gateway process instead of once per request.
static TLS_TRUST_NOTIFIED: AtomicBool = AtomicBool::new(false);

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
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
            GatewayError::Io(_) | GatewayError::Other(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error".to_owned(),
            ),
            GatewayError::Json(error) => (StatusCode::BAD_REQUEST, error.to_string()),
        };
        (status, axum::Json(json!({"error": {"message": message}}))).into_response()
    }
}

fn log_gateway_error(error: &GatewayError) {
    let error_chain = format_error_chain(error);
    // Typed, not a substring match on free-form error text: an ordinary HTTP
    // error or a rejected request must not be reported as a TLS failure.
    // `Upstream`/`UpstreamStatus` carry a rendered message, so the string
    // form is the fallback only for those variants.
    let tls_failure = match error {
        GatewayError::Http(_) | GatewayError::Io(_) | GatewayError::Other(_) => {
            tls_trust_failure(error)
        }
        GatewayError::Upstream(_) | GatewayError::UpstreamStatus { .. } => {
            is_tls_trust_failure(&error_chain)
        }
        GatewayError::BadRequest(_)
        | GatewayError::Unauthorized
        | GatewayError::Forbidden(_)
        | GatewayError::PayloadTooLarge
        | GatewayError::Json(_) => false,
    };
    if tls_failure {
        report_tls_trust_failure();
    }
    match error {
        GatewayError::Unauthorized => {}
        GatewayError::BadRequest(_)
        | GatewayError::Forbidden(_)
        | GatewayError::PayloadTooLarge
        | GatewayError::Json(_) => {
            tracing::warn!(error = %error_chain, "gateway request rejected");
        }
        GatewayError::Upstream(_) | GatewayError::UpstreamStatus { .. } | GatewayError::Http(_) => {
            tracing::error!(error = %error_chain, "gateway upstream request failed");
        }
        GatewayError::Io(_) | GatewayError::Other(_) => {
            tracing::error!(error = %error_chain, "gateway request failed");
        }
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
    // A standalone, fixed event that doctor consumes. Free-form error text is
    // not evidence of a handshake failure: only this line, written when the
    // typed certificate rejection above was observed, counts as one.
    tracing::warn!(event = TLS_CERTIFICATE_EVENT, "{TLS_CERTIFICATE_EVENT}");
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
