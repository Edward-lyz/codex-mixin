use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE};
use serde::Serialize;

use super::UpstreamAccess;
use super::body::{JsonBody, JsonFile, prepare_json_body};
use crate::error::GatewayError;
use crate::provider::AwsSigV4AuthConfig;
use crate::provider::tunnel::codec;

// Both JSON send paths can surface transport errors to downstream clients.
// Preserve reqwest's error classification for failover without the upstream URL.
fn without_request_url(error: GatewayError) -> GatewayError {
    match error {
        GatewayError::Http(error) => GatewayError::Http(error.without_url()),
        other => other,
    }
}

impl UpstreamAccess {
    pub(crate) async fn send_json<T>(
        &self,
        request: reqwest::RequestBuilder,
        value: T,
        aws: Option<&AwsSigV4AuthConfig>,
    ) -> Result<reqwest::Response, GatewayError>
    where
        T: Serialize + Send + 'static,
    {
        let (client, base) = request.build_split();
        let base = base.map_err(reqwest::Error::without_url)?;
        let mut endpoint = base.url().clone();
        endpoint.set_query(None);
        endpoint.set_fragment(None);
        let support = if crate::provider::tunnel::is_tunnel(endpoint.as_str()) {
            // Tunnel v2 negotiates its own compression inside H2. Skip both gzip and OPTIONS.
            Some(false)
        } else {
            self.gzip_support.lock().await.get(&endpoint).copied()
        };
        let (prepared, value) =
            prepare_json_body(value, support != Some(false), aws.is_some()).await?;
        drop(value);
        self.send_prepared_json(client, base, endpoint, support, prepared, aws)
            .await
            .map_err(without_request_url)
    }

    pub(crate) async fn send_json_retaining<T>(
        &self,
        request: reqwest::RequestBuilder,
        value: T,
        aws: Option<&AwsSigV4AuthConfig>,
        thread: Option<&str>,
    ) -> Result<(reqwest::Response, T), GatewayError>
    where
        T: Serialize + Send + 'static,
    {
        let (client, base) = request.build_split();
        let base = base.map_err(reqwest::Error::without_url)?;
        let mut endpoint = base.url().clone();
        endpoint.set_query(None);
        endpoint.set_fragment(None);
        let scope =
            if aws.is_none() && self.budget.is_none() && !crate::ech::is_official_url(&endpoint) {
                codec::direct_scope(&base, thread)
            } else {
                None
            };
        let has_base = scope
            .as_deref()
            .is_some_and(|s| self.direct_history.supports_splice(s));
        let support = if has_base || crate::provider::tunnel::is_tunnel(endpoint.as_str()) {
            Some(false)
        } else {
            self.gzip_support.lock().await.get(&endpoint).copied()
        };
        let (prepared, value) =
            prepare_json_body(value, support != Some(false), aws.is_some()).await?;
        let candidate = match (&prepared.raw.body, scope) {
            (JsonBody::Memory(bytes), Some(scope)) => Some((scope, bytes.clone())),
            _ => None,
        };
        let mut delivered = None;
        if has_base
            && let Some((scope, raw)) = &candidate
            && let Some(mut attempt) = base.try_clone()
            && let Some(bytes) = self
                .direct_history
                .direct_body(scope, raw.clone(), attempt.headers_mut())
                .await?
        {
            let wire = JsonFile {
                length: bytes.len() as u64,
                body: JsonBody::Memory(bytes),
                sha256: None,
            };
            let response = self
                .send_json_file(&client, attempt, wire, false, None)
                .await
                .map_err(without_request_url)?;
            if !codec::is_miss(&response) {
                delivered = Some(response);
            } else {
                // Only the authenticated pre-dispatch miss marker permits a replay.
                tracing::debug!("remote history expired; sending independent JSON once");
            }
        }
        let mut response = match delivered {
            Some(response) => response,
            None => self
                .send_prepared_json(client, base, endpoint, support, prepared, aws)
                .await
                .map_err(without_request_url)?,
        };
        if let Some((scope, raw)) = candidate
            && response.status().is_success()
        {
            self.direct_history
                .remember_direct(scope, raw, response.headers_mut())
                .await?;
            if has_base && response.headers().contains_key(codec::RESPONSE) {
                let (parts, body) =
                    axum::http::Response::<reqwest::Body>::from(response).into_parts();
                response = codec::receive(
                    parts,
                    axum::body::Body::new(body),
                    self.config.request_timeout,
                )?;
            }
        }
        Ok((response, value))
    }

    async fn send_prepared_json(
        &self,
        client: reqwest::Client,
        base: reqwest::Request,
        endpoint: reqwest::Url,
        support: Option<bool>,
        prepared: super::body::PreparedJson,
        aws: Option<&AwsSigV4AuthConfig>,
    ) -> Result<reqwest::Response, GatewayError> {
        let Some(gzip) = prepared.gzip else {
            return self
                .send_json_file(&client, base, prepared.raw, false, aws)
                .await;
        };
        if support.is_none() {
            let mut probe = base.try_clone().ok_or_else(|| {
                GatewayError::Other(anyhow::anyhow!("cannot negotiate JSON request encoding"))
            })?;
            *probe.method_mut() = reqwest::Method::OPTIONS;
            probe.headers_mut().remove(CONTENT_LENGTH);
            probe.headers_mut().remove(CONTENT_ENCODING);
            let response = self
                .send_official(reqwest::RequestBuilder::from_parts(client.clone(), probe))
                .await?;
            let accepts_gzip = response
                .headers()
                .get(ACCEPT_ENCODING)
                .and_then(|header| header.to_str().ok())
                .is_some_and(accepts_gzip);
            self.gzip_support
                .lock()
                .await
                .insert(endpoint.clone(), accepts_gzip);
            if !accepts_gzip {
                tracing::debug!(
                    "upstream did not advertise gzip request support; sending original JSON"
                );
                return self
                    .send_json_file(&client, base, prepared.raw, false, aws)
                    .await;
            }
        }
        let retry = base.try_clone().ok_or_else(|| {
            GatewayError::Other(anyhow::anyhow!(
                "cannot replay JSON request after encoding rejection"
            ))
        })?;
        let response = self.send_json_file(&client, base, gzip, true, aws).await?;
        if response.status() != reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE {
            return Ok(response);
        }
        // A 415 rejects the representation before execution. Never replay on
        // connection errors, timeouts, 413, or other application failures.
        tracing::warn!(
            status = 415,
            request_encoding = "gzip",
            "upstream rejected compressed JSON; retrying the original representation once"
        );
        drop(response);
        let response = self
            .send_json_file(&client, retry, prepared.raw, false, aws)
            .await?;
        if response.status().is_success() {
            self.gzip_support.lock().await.insert(endpoint, false);
        }
        Ok(response)
    }

    async fn send_json_file(
        &self,
        client: &reqwest::Client,
        base: reqwest::Request,
        body: JsonFile,
        gzip: bool,
        aws: Option<&AwsSigV4AuthConfig>,
    ) -> Result<reqwest::Response, GatewayError> {
        let builder = reqwest::RequestBuilder::from_parts(client.clone(), base);
        let builder = match body.body {
            JsonBody::Memory(bytes) => builder.body(bytes),
            JsonBody::File(file) => builder.body(file),
        };
        let mut request = builder.build()?;
        // These headers describe the bytes produced here, not a client or
        // provider's custom headers from before protocol conversion.
        request.headers_mut().remove(CONTENT_ENCODING);
        request.headers_mut().insert(
            CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        request.headers_mut().insert(
            CONTENT_LENGTH,
            reqwest::header::HeaderValue::from_str(&body.length.to_string())
                .map_err(|error| GatewayError::Other(error.into()))?,
        );
        if gzip {
            request.headers_mut().insert(
                CONTENT_ENCODING,
                reqwest::header::HeaderValue::from_static("gzip"),
            );
        }
        if let Some(aws) = aws {
            crate::provider::sign_aws_request(
                &mut request,
                aws,
                body.sha256.ok_or_else(|| {
                    GatewayError::Other(anyhow::anyhow!("signed JSON payload digest is missing"))
                })?,
                std::time::SystemTime::now(),
            )?;
        }
        // Start at the actual POST, not at serialization, OPTIONS or a
        // previous rejected representation. The header wait consumes budget.
        let started = tokio::time::Instant::now();
        let mut response = self
            .send_official(reqwest::RequestBuilder::from_parts(client.clone(), request))
            .await?;
        if !response.status().is_success() {
            response
                .extensions_mut()
                .insert(JsonErrorDeadline(started + self.config.request_timeout));
        }
        Ok(response)
    }
}

#[derive(Clone, Copy)]
pub(super) struct JsonErrorDeadline(tokio::time::Instant);

impl JsonErrorDeadline {
    /// Error bodies from the idle-only client are ordinary bounded reads.
    /// Preserve reqwest timeout classification for the existing failover policy.
    pub(super) fn enforce(self, response: reqwest::Response) -> reqwest::Response {
        use futures_util::StreamExt;
        let response = axum::http::Response::<reqwest::Body>::from(response);
        response
            .map(|body| {
                let mut stream = axum::body::Body::new(body).into_data_stream();
                reqwest::Body::wrap_stream(async_stream::stream! {
                    let deadline = tokio::time::sleep_until(self.0);
                    tokio::pin!(deadline);
                    loop {
                        tokio::select! {
                            biased;
                            _ = &mut deadline => {
                                yield Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
                                return;
                            }
                            chunk = stream.next() => match chunk {
                                Some(chunk) => yield chunk.map_err(std::io::Error::other),
                                None => return,
                            }
                        }
                    }
                })
            })
            .into()
    }
}

fn accepts_gzip(header: &str) -> bool {
    header.split(',').any(|encoding| {
        let mut parts = encoding.trim().split(';');
        if !matches!(parts.next().map(str::trim), Some("gzip" | "*")) {
            return false;
        }
        parts.all(|parameter| {
            parameter
                .trim()
                .strip_prefix("q=")
                .and_then(|quality| quality.parse::<f32>().ok())
                .is_some_and(|quality| quality > 0.0 && quality <= 1.0)
        })
    })
}
