//! Request-local transport evidence. Extensions never become upstream headers.
use std::time::Instant;

use reqwest::{Client, Request, RequestBuilder, Response};
use uuid::Uuid;

use crate::error::{GatewayError, ModelUnavailable, UpstreamReported};
use crate::provider::ProviderProtocol;

// Only Mixin assigns the context. A provider can echo the same message or
// error code in its response body and must still be treated as an HTTP peer.
pub(crate) fn is_subscription_reserve(error: &GatewayError) -> bool {
    matches!(error, GatewayError::UpstreamStatus {
        status: reqwest::StatusCode::TOO_MANY_REQUESTS, context, ..
    } if context == super::subscription::RESERVE_CONTEXT)
}

pub(crate) fn is_local_limit(error: &GatewayError) -> bool {
    matches!(error, GatewayError::UpstreamStatus {
        status: reqwest::StatusCode::TOO_MANY_REQUESTS, context, ..
    } if context == super::agy::WORKER_POOL_CONTEXT)
        || is_subscription_reserve(error)
}

/// Free-form errors and their sources can include upstream data. Use these
/// categories in the final request and failover logs as well as telemetry.
pub(crate) fn safe_error_kind(error: &GatewayError) -> &'static str {
    match error {
        GatewayError::BadRequest(_) => "bad_request",
        GatewayError::Other(inner) if inner.is::<ModelUnavailable>() => "bad_request",
        GatewayError::Unauthorized => "unauthorized",
        GatewayError::Forbidden(_) => "forbidden",
        GatewayError::PayloadTooLarge => "payload_too_large",
        GatewayError::UpstreamStatus { .. } if is_subscription_reserve(error) => "quota_reserve",
        GatewayError::UpstreamStatus { .. } if is_local_limit(error) => "local_worker_busy",
        GatewayError::UpstreamStatus { .. } => "upstream_status",
        GatewayError::Upstream(_) => "upstream_error",
        GatewayError::Other(inner) if inner.is::<UpstreamReported>() => "upstream_error",
        GatewayError::Http(_) => "http_error",
        GatewayError::Io(_) => "io_error",
        GatewayError::Json(_) => "json_error",
        GatewayError::Other(_) => "internal_error",
    }
}

/// A failed attempt can still be followed by a successful fallback. Keep
/// this separate from the final request error and from usage accounting.
pub(crate) fn log_provider_failure(
    provider_id: &str,
    catalog_slug: &str,
    upstream_model_id: &str,
    protocol: ProviderProtocol,
    error: &GatewayError,
) {
    let (http_status, (error_kind, next_step)) = match error {
        GatewayError::UpstreamStatus { .. } if is_subscription_reserve(error) => {
            (None, (safe_error_kind(error), "check_provider_quota"))
        }
        GatewayError::UpstreamStatus { .. } if is_local_limit(error) => {
            (None, (safe_error_kind(error), "retry_later"))
        }
        GatewayError::UpstreamStatus { status, body, .. } => {
            (Some(status.as_u16()), status_diagnostic(*status, body))
        }
        GatewayError::Http(error) => {
            let diagnosis = if error.is_timeout() {
                ("timeout", "check_provider_latency")
            } else if error.is_connect() {
                ("connection", "check_endpoint_and_proxy")
            } else if error.is_body() || error.is_decode() {
                ("response_body", "check_provider_response")
            } else {
                ("transport", "check_provider_connection")
            };
            (None, diagnosis)
        }
        GatewayError::Upstream(_) => (None, ("upstream_error", "check_provider_status")),
        GatewayError::Other(inner) if inner.is::<UpstreamReported>() => {
            (None, ("upstream_error", "check_provider_status"))
        }
        _ => return,
    };
    tracing::warn!(
        event = "provider_attempt_failed",
        provider_id,
        upstream_model_id,
        catalog_slug,
        ?protocol,
        http_status,
        error_kind,
        next_step,
        "provider attempt failed before streaming"
    );
}

fn status_diagnostic(status: reqwest::StatusCode, body: &str) -> (&'static str, &'static str) {
    use reqwest::StatusCode;

    match status {
        StatusCode::UNAUTHORIZED => ("authentication", "check_provider_credentials"),
        StatusCode::PAYMENT_REQUIRED => ("payment_required", "check_provider_billing"),
        StatusCode::FORBIDDEN => ("forbidden", "check_model_access"),
        StatusCode::NOT_FOUND => ("not_found", "check_model_and_endpoint"),
        StatusCode::PAYLOAD_TOO_LARGE => ("payload_too_large", "reduce_request_size"),
        StatusCode::TOO_MANY_REQUESTS => limit_diagnostic(body),
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => {
            ("timeout", "check_provider_latency")
        }
        _ if status.is_server_error() => ("server_error", "check_provider_status"),
        _ if status.is_client_error() => ("request_rejected", "check_request_parameters"),
        _ => ("unexpected_status", "check_provider_endpoint"),
    }
}

// Only known machine codes from the bounded error body can refine a 429.
// Free text and unknown codes can contain private data or echoed instructions.
fn limit_diagnostic(body: &str) -> (&'static str, &'static str) {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        let error = &value["error"];
        for field in ["code", "type"] {
            match error[field].as_str() {
                Some("insufficient_quota") => return ("quota_exhausted", "check_provider_quota"),
                Some("rate_limit_error" | "rate_limit_exceeded") => {
                    return ("rate_limited", "retry_later");
                }
                _ => {}
            }
        }
    }
    ("limit_reached", "check_provider_limits")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OfficialTransport {
    Ech(Uuid),
    DirectFallback,
    Default,
    Untracked,
}

#[derive(Clone, Debug)]
pub(crate) struct TransportTrace {
    request_id: Uuid,
    transport: OfficialTransport,
    attempt: u8,
    request_kind: &'static str,
    pub(super) provider_id: Option<String>,
}

impl TransportTrace {
    pub(crate) fn new(transport: OfficialTransport) -> Self {
        Self {
            request_id: Uuid::new_v4(),
            transport,
            attempt: 1,
            request_kind: "gateway",
            provider_id: None,
        }
    }

    pub(crate) fn diagnostic(transport: OfficialTransport) -> Self {
        Self {
            request_kind: "diagnostic",
            ..Self::new(transport)
        }
    }

    pub(crate) fn uses_ech(&self) -> bool {
        matches!(self.transport, OfficialTransport::Ech(_))
    }

    pub(crate) fn direct_retry(self) -> Self {
        Self {
            transport: OfficialTransport::DirectFallback,
            attempt: 2,
            ..self
        }
    }

    fn name(&self) -> &'static str {
        match self.transport {
            OfficialTransport::Ech(_) => "ech",
            OfficialTransport::DirectFallback => "direct_fallback",
            OfficialTransport::Default => "default",
            OfficialTransport::Untracked => "untracked",
        }
    }

    fn transport_id(&self) -> Uuid {
        match self.transport {
            OfficialTransport::Ech(id) => id,
            _ => Uuid::nil(),
        }
    }

    pub(crate) async fn execute(
        &self,
        client: &Client,
        request: Request,
    ) -> reqwest::Result<Response> {
        let host = request.url().host_str().unwrap_or("unknown").to_owned();
        let method = request.method().clone();
        let started = Instant::now();
        tracing::info!(event = "official_http_request", request_id = %self.request_id, request_kind = self.request_kind,
            transport = self.name(), transport_id = %self.transport_id(), attempt = self.attempt,
            host, method = %method, "official HTTP request started");
        let response = client.execute(request).await;
        match &response {
            Ok(response) => {
                // rustls with_ech rejects the handshake before HTTP when ECH
                // is not accepted. A response from that client proves ECH.
                tracing::info!(event = "official_http_response", request_id = %self.request_id, request_kind = self.request_kind,
                    transport = self.name(), transport_id = %self.transport_id(), attempt = self.attempt,
                    host, method = %method, status = response.status().as_u16(),
                    peer_ip = ?response.remote_addr().map(|peer| peer.ip()),
                    peer_port = ?response.remote_addr().map(|peer| peer.port()),
                    ech_accepted = self.uses_ech(), elapsed_ms = started.elapsed().as_millis(),
                    phase = "response_headers", "official HTTP response received");
            }
            Err(error) => {
                // Error URLs can contain query secrets. Log categories only.
                tracing::warn!(event = "official_http_error", request_id = %self.request_id, request_kind = self.request_kind,
                    transport = self.name(), transport_id = %self.transport_id(), attempt = self.attempt,
                    host, method = %method, connect_error = error.is_connect(), timeout = error.is_timeout(),
                    elapsed_ms = started.elapsed().as_millis(), "official HTTP request failed");
            }
        }
        response
    }
}

pub(crate) fn attach_trace(
    builder: RequestBuilder,
    transport: OfficialTransport,
    provider_id: Option<&str>,
) -> reqwest::Result<RequestBuilder> {
    let mut trace = TransportTrace::new(transport);
    trace.provider_id = provider_id.map(str::to_owned);
    attach_trace_for(builder, trace)
}

pub(crate) fn attach_trace_for(
    builder: RequestBuilder,
    trace: TransportTrace,
) -> reqwest::Result<RequestBuilder> {
    let (client, request) = builder.build_split();
    let request = request?;
    let no_body = request.body().is_none();
    let mut message: axum::http::Request<reqwest::Body> = request.try_into()?;
    message.extensions_mut().insert(trace);
    let mut request = Request::try_from(message)?;
    if no_body {
        *request.body_mut() = None;
    }
    Ok(RequestBuilder::from_parts(client, request))
}

pub(crate) fn take_trace(request: Request) -> reqwest::Result<(Request, Option<TransportTrace>)> {
    let no_body = request.body().is_none();
    let mut message: axum::http::Request<reqwest::Body> = request.try_into()?;
    let trace = message.extensions_mut().remove::<TransportTrace>();
    let mut request = Request::try_from(message)?;
    if no_body {
        *request.body_mut() = None;
    }
    Ok((request, trace))
}
