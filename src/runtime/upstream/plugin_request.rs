//! Shared contract for host-owned plugin provider and probe requests.
use crate::error::GatewayError;
use serde_json::Value;

pub(crate) fn resolve_native_plugin_request(
    default_url: &reqwest::Url,
    prepared: &crate::plugin::PreparedUpstreamRequest,
    policy: &crate::provider::ProviderRequestPolicy,
    body: &mut Value,
    requires_policy: impl FnOnce() -> Result<bool, GatewayError>,
) -> Result<(reqwest::Url, reqwest::header::HeaderMap), GatewayError> {
    let target_url = match prepared.url.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed = reqwest::Url::parse(raw.trim()).map_err(|_| {
                GatewayError::Upstream("native plugin returned an invalid upstream URL".to_owned())
            })?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
                || parsed.fragment().is_some()
            {
                return Err(GatewayError::Upstream(
                    "native plugin upstream URL must use http or https".to_owned(),
                ));
            }
            parsed
        }
        _ => default_url.clone(),
    };
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in &prepared.headers {
        let header_name =
            reqwest::header::HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| {
                GatewayError::Upstream("native plugin returned an invalid header name".to_owned())
            })?;
        let lower = header_name.as_str();
        if lower.starts_with("proxy-")
            || matches!(
                lower,
                "host"
                    | "connection"
                    | "content-length"
                    | "transfer-encoding"
                    | "upgrade"
                    | "te"
                    | "trailer"
                    | "keep-alive"
                    | "x-codex-mixin-client-key"
            )
        {
            return Err(GatewayError::Upstream(
                "native plugin returned a forbidden upstream header".to_owned(),
            ));
        }
        if policy
            .session_affinity_header
            .as_deref()
            .is_some_and(|affinity| affinity.eq_ignore_ascii_case(lower))
            || policy
                .request_id_headers
                .iter()
                .any(|id_header| id_header.eq_ignore_ascii_case(lower))
        {
            continue;
        }
        let header_value = reqwest::header::HeaderValue::from_str(value).map_err(|_| {
            GatewayError::Upstream("native plugin returned an invalid header value".to_owned())
        })?;
        headers.insert(header_name, header_value);
    }
    if let Some(patch) = prepared.body_patch.as_ref().and_then(Value::as_object) {
        if !patch.is_empty() && requires_policy()? {
            return Err(GatewayError::BadRequest(
                "required request policy cannot inspect a late provider body patch".into(),
            ));
        }
        if let Some(target) = body.as_object_mut() {
            for (key, value) in patch {
                target.insert(key.clone(), value.clone());
            }
        }
    }
    Ok((target_url, headers))
}
