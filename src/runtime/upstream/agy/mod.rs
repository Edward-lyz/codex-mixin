//! Personal Antigravity transport through the official CLI's terminal UI.
//!
//! Every upstream model request is built and sent by the AGY CLI itself. The
//! gateway normalizes the client's Gemini request into AGY's conversation
//! store, resumes that conversation in a resident terminal UI process, and
//! streams the planner rows the CLI writes back as Gemini SSE events.

mod fingerprint;
mod history;
mod profile;
mod sessions;

use std::hash::{Hash, Hasher};

use bytes::Bytes;
use futures_util::stream::BoxStream;
use serde_json::Value;
use tokio::sync::OwnedSemaphorePermit;

use super::UpstreamAccess;
use crate::error::GatewayError;
use crate::provider::{ProviderRuntime, agy, auth};
pub(crate) use sessions::AgySessions;

/// Concurrent model turns across all personal AGY sessions. The warmup
/// reservation keeps one slot free for real requests.
pub(super) const MAX_WORKERS: usize = 4;
// This context is set only when the local pool rejects a turn. The 429
// remains part of the client and failover contract, not an HTTP observation.
pub(super) const WORKER_POOL_CONTEXT: &str = "personal Antigravity transport";
/// Effort variants tried when a client asks for `off`/`none` and the model
/// has no none variant; the first catalogue match wins.
const EFFORT_FALLBACK_ORDER: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Preferred effort levels when the client sends no effort and the
/// directory lists no bare (suffix-free) variant: medium first, like the
/// gateway's default for other providers.
const DEFAULT_EFFORT_PREFERENCE: [&str; 6] = ["medium", "high", "low", "xhigh", "max", "none"];

impl UpstreamAccess {
    pub(crate) fn reserve_agy_warmup(&self) -> Option<OwnedSemaphorePermit> {
        let mut reserved = self.agy_workers.clone().try_acquire_many_owned(2).ok()?;
        let permit = reserved.split(1)?;
        drop(reserved);
        Some(permit)
    }

    async fn check_agy_quota(
        &self,
        provider: &ProviderRuntime,
        model: &str,
        token: &auth::agy::PersonalToken,
        login: &[u8],
    ) -> Result<(), GatewayError> {
        let owner = ring::digest::digest(&ring::digest::SHA256, login);
        self.check_subscription(provider.id(), owner, Some(model), async {
            let headers = token.headers().await?;
            let windows =
                agy::quota_with_client(&self.official_client, provider, Some(headers)).await?;
            Ok(windows
                .into_iter()
                .map(|window| crate::provider::SubscriptionWindow {
                    remaining_percent: window.remaining_percent,
                    reset_at: window
                        .reset_at
                        .as_deref()
                        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                        .map(|time| time.timestamp()),
                    model_prefixes: Some(agy::quota_prefixes(&window.id)),
                })
                .collect())
        })
        .await
    }

    pub(crate) async fn send_resumed_gemini(
        &self,
        provider: &ProviderRuntime,
        model: &str,
        request: Value,
        effort: Option<&str>,
        thread: Option<&str>,
    ) -> Result<BoxStream<'static, Result<Bytes, reqwest::Error>>, GatewayError> {
        let permit = self.agy_workers.clone().try_acquire_owned().map_err(|_| {
            GatewayError::UpstreamStatus {
                status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                body: "All personal Antigravity workers are busy".to_owned(),
                content_type: None,
                context: WORKER_POOL_CONTEXT.to_owned(),
            }
        })?;
        self.send_resumed_gemini_reserved(provider, model, request, effort, thread, permit)
            .await
    }

    pub(crate) async fn send_resumed_gemini_reserved(
        &self,
        provider: &ProviderRuntime,
        model: &str,
        request: Value,
        effort: Option<&str>,
        thread: Option<&str>,
        permit: OwnedSemaphorePermit,
    ) -> Result<BoxStream<'static, Result<Bytes, reqwest::Error>>, GatewayError> {
        let definition = provider.definition();
        agy::require_native_account(definition)?;
        let program = crate::platform::agent_cli::find_command("agy").ok_or_else(|| {
            GatewayError::Upstream(
                "Install Antigravity CLI (agy) to use the personal provider".to_owned(),
            )
        })?;
        let token = auth::agy::personal_token(definition).await?;
        let login_expiry = token.expiry();
        let login = token.cli_login()?;
        let normalized = fingerprint::normalize(&request).map_err(|error| {
            GatewayError::BadRequest(format!(
                "the personal Antigravity CLI cannot represent this request: {error}"
            ))
        })?;
        let (model_arg, effort_arg) = cli_model_flags(provider, model, effort)?;
        self.check_agy_quota(provider, &model_arg, &token, &login)
            .await?;
        let fingerprint = session_fingerprint(&model_arg, effort_arg, &normalized);
        let bridge = self.claude_code.bridge().await?;
        let key = thread.map(|thread| (provider.id().to_owned(), thread.to_owned()));
        let reused = match &key {
            Some(key) => self.agy.take(key).await,
            None => None,
        };
        // The CLI reads its login document once at startup. A refreshed
        // token cannot reach a process started with the previous one, so
        // rebuild the session rather than let its token lapse mid-turn.
        let reused = reused.filter(|session| session.started_with_login_expiry(login_expiry));
        let planned = reused.and_then(|session| {
            let plan = sessions::plan(&session, &normalized.pieces, fingerprint);
            plan.map(|plan| (session, plan))
        });
        // A failed MCP delivery has already reserved this send. Rebuild from
        // the client's completed history without charging or running tools twice.
        let (resumed, charge_on_start) = match planned {
            Some((session, plan)) => {
                self.charge_send().await?;
                (sessions::continue_session(session, plan).await?, None)
            }
            None => (None, Some(self)),
        };
        let mut session = match resumed {
            Some(session) => session,
            None => {
                sessions::spawn(
                    &bridge,
                    provider,
                    &program,
                    &login,
                    login_expiry,
                    &normalized,
                    &model_arg,
                    effort_arg,
                    fingerprint,
                    &self.agy,
                    charge_on_start,
                )
                .await?
            }
        };
        session.accept(&normalized.pieces);
        let tools = normalized.tools;
        let (sender, receiver) = tokio::sync::mpsc::channel(sessions::EVENT_QUEUE);
        let sessions = self.agy.clone();
        tokio::spawn(async move {
            let _permit = permit;
            sessions::drive(session, sessions, key, tools, sender).await;
        });
        Ok(sessions::byte_stream(receiver))
    }

    /// Warm the prompt cache of the resident AGY CLI session for `thread` by
    /// submitting a short prompt through its terminal. Returns None when no
    /// matching session is resident (the caller falls back to a new session,
    /// whose prompt carries a fresh conversation id and cannot hit the cache).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn warm_resumed_gemini_reserved(
        &self,
        provider: &ProviderRuntime,
        model: &str,
        request: &Value,
        effort: Option<&str>,
        thread: &str,
        prompt: &str,
        permit: OwnedSemaphorePermit,
    ) -> Option<Result<BoxStream<'static, Result<Bytes, reqwest::Error>>, GatewayError>> {
        let definition = provider.definition();
        let normalized = fingerprint::normalize(request).ok()?;
        let (model_arg, effort_arg) = cli_model_flags(provider, model, effort).ok()?;
        agy::require_native_account(definition).ok()?;
        let token = auth::agy::personal_token(definition).await.ok()?;
        let login = token.cli_login().ok()?;
        if let Err(error) = self
            .check_agy_quota(provider, &model_arg, &token, &login)
            .await
        {
            return Some(Err(error));
        }
        let fingerprint = session_fingerprint(&model_arg, effort_arg, &normalized);
        let key = (provider.id().to_owned(), thread.to_owned());
        let session = self.agy.take(&key).await?;
        let same_history = session.fingerprint == fingerprint
            && normalized.pieces.len() <= session.accepted.len()
            && normalized
                .pieces
                .iter()
                .zip(&session.accepted)
                .all(|(left, right)| left.same(right));
        let login_ok = session.started_with_login_expiry(token.expiry());
        if !same_history || !login_ok || session.has_pending_calls() {
            self.agy.put(key, session).await;
            return None;
        }
        if let Err(error) = session.ensure_model_family().await {
            tracing::warn!(error = %error, "AGY generation metadata patch failed");
        }
        if session.submit(prompt).await.is_err() {
            return None;
        }
        let accepted = session.accepted.clone();
        let tools = normalized.tools;
        let (sender, receiver) = tokio::sync::mpsc::channel(sessions::EVENT_QUEUE);
        let sessions = self.agy.clone();
        tokio::spawn(async move {
            let _permit = permit;
            sessions::drive_warm(session, sessions, key, tools, sender, accepted).await;
        });
        Some(Ok(sessions::byte_stream(receiver)))
    }

    /// HTTP Gemini endpoint for providers that are not the personal AGY CLI
    /// (the Gemini CLI preset and custom Gemini-compatible providers).
    pub(crate) async fn send_gemini_http(
        &self,
        provider: &ProviderRuntime,
        upstream_model_id: &str,
        hash_key: Option<&str>,
        mut payload: Value,
    ) -> Result<reqwest::Response, GatewayError> {
        let native = self
            .gemini_http_headers(provider, upstream_model_id, &mut payload, None)
            .await?;
        let (mut upstream, mut payload) = self
            .send_provider_json_retaining(
                provider,
                crate::provider::ProviderProtocol::GoogleGemini,
                upstream_model_id,
                (hash_key, None),
                native.as_ref(),
                payload,
            )
            .await?;
        if upstream.status() == reqwest::StatusCode::UNAUTHORIZED
            && let Some(native) = native.as_ref()
        {
            tracing::warn!(
                provider_id = provider.id(),
                "refreshing Gemini OAuth token after upstream rejected credentials"
            );
            drop(upstream);
            let refreshed_headers = self
                .gemini_http_headers(provider, upstream_model_id, &mut payload, Some(native))
                .await?;
            let (response, retained_payload) = self
                .send_provider_json_retaining(
                    provider,
                    crate::provider::ProviderProtocol::GoogleGemini,
                    upstream_model_id,
                    (hash_key, None),
                    refreshed_headers.as_ref(),
                    payload,
                )
                .await?;
            upstream = response;
            payload = retained_payload;
        }
        if upstream.status() == reqwest::StatusCode::BAD_REQUEST {
            upstream = self
                .handle_gemini_bad_request(provider, upstream_model_id, hash_key, payload, upstream)
                .await?;
        }
        if !upstream.status().is_success() {
            return Err(super::body::response_error(
                upstream,
                format!("provider {} gemini endpoint", provider.id()),
            )
            .await?);
        }
        Ok(upstream)
    }

    async fn gemini_http_headers(
        &self,
        provider: &ProviderRuntime,
        model: &str,
        payload: &mut Value,
        rejected: Option<&reqwest::header::HeaderMap>,
    ) -> anyhow::Result<Option<reqwest::header::HeaderMap>> {
        if !provider.uses_code_assist_oauth() {
            return Ok(None);
        }
        let rejected = rejected
            .and_then(|headers| headers.get(reqwest::header::AUTHORIZATION))
            .and_then(|header| header.to_str().ok())
            .and_then(|bearer| bearer.strip_prefix("Bearer "));
        let (project, headers) = provider
            .code_assist_oauth(&self.client, model, rejected)
            .await?;
        payload["project"] = serde_json::json!(project);
        Ok(Some(headers))
    }

    async fn handle_gemini_bad_request(
        &self,
        provider: &ProviderRuntime,
        upstream_model_id: &str,
        hash_key: Option<&str>,
        payload: Value,
        upstream: reqwest::Response,
    ) -> Result<reqwest::Response, GatewayError> {
        let content_type = upstream
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .cloned();
        let error_text = super::body::read_error_text(upstream).await?;
        if error_text.contains("thought signature") || error_text.contains("thought_signature") {
            tracing::warn!(
                provider_id = provider.id(),
                upstream_model_id = %upstream_model_id,
                "upstream rejected thought signature, retrying with sentinel bypass"
            );
            let mut retry_payload = payload;
            crate::protocol::gemini::sanitize_thought_signatures_in_gemini_payload(
                &mut retry_payload,
            );
            let retry_headers = self
                .gemini_http_headers(provider, upstream_model_id, &mut retry_payload, None)
                .await?;
            self.send_provider_json(
                provider,
                crate::provider::ProviderProtocol::GoogleGemini,
                upstream_model_id,
                hash_key,
                retry_headers.as_ref(),
                retry_payload,
            )
            .await
        } else {
            Err(GatewayError::UpstreamStatus {
                status: reqwest::StatusCode::BAD_REQUEST,
                body: error_text,
                content_type,
                context: format!("provider {} gemini endpoint", provider.id()),
            })
        }
    }
}

fn session_fingerprint(
    model: &str,
    effort: Option<&str>,
    normalized: &fingerprint::Normalized,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    model.hash(&mut hasher);
    effort.hash(&mut hasher);
    normalized.rules.hash(&mut hasher);
    normalized.tools.fingerprint().hash(&mut hasher);
    hasher.finish()
}

fn cli_effort(effort: &str) -> Result<&'static str, GatewayError> {
    match effort {
        "minimal" | "low" => Ok("low"),
        "medium" => Ok("medium"),
        "high" => Ok("high"),
        "xhigh" => Ok("xhigh"),
        "max" | "ultra" => Ok("max"),
        "none" | "off" => Ok("none"),
        other => Err(GatewayError::BadRequest(format!(
            "unsupported reasoning effort for the personal Antigravity CLI: {other}"
        ))),
    }
}

/// Choose the CLI model and effort flags. Passing a suffixed model together
/// with a conflicting --effort makes the CLI fall back to its default model,
/// so at most one of them carries the effort.
fn cli_model_flags(
    provider: &ProviderRuntime,
    model: &str,
    effort: Option<&str>,
) -> Result<(String, Option<&'static str>), GatewayError> {
    let known = provider
        .definition()
        .cached_models
        .iter()
        .map(|candidate| candidate.id.as_str())
        .collect::<Vec<_>>();
    if !known.is_empty() && !known.iter().any(|id| id.eq_ignore_ascii_case(model)) {
        return Err(GatewayError::Other(
            crate::error::ModelUnavailable(format!("unknown personal Antigravity model: {model}"))
                .into(),
        ));
    }
    let canonical = known
        .iter()
        .find(|id| id.eq_ignore_ascii_case(model))
        .copied()
        .unwrap_or(model);
    if let Some(folded) = provider
        .definition()
        .cached_models
        .iter()
        .find(|candidate| candidate.id == canonical && !candidate.aliases.is_empty())
    {
        return folded_model_flags(folded, effort);
    }
    let Some(effort) = effort else {
        return Ok((canonical.to_owned(), None));
    };
    let mapped = cli_effort(effort)?;
    let (base, suffix_level) = agy::split_effort_suffix(canonical);
    let base = base.to_owned();
    let has_variant = |level: &str| {
        let names: &[&str] = match level {
            "low" => &["low", "minimal"],
            "max" => &["max", "ultra"],
            other => &[other],
        };
        names.iter().any(|name| {
            let variant = format!("{base}-{name}");
            known.iter().any(|id| id.eq_ignore_ascii_case(&variant))
        })
    };
    if known.is_empty() {
        if mapped == "none" {
            return Ok((canonical.to_owned(), None));
        }
        let effort_arg = match suffix_level {
            Some(level) if level == mapped => None,
            _ => Some(mapped),
        };
        let model_arg = if effort_arg.is_some() {
            base
        } else {
            canonical.to_owned()
        };
        return Ok((model_arg, effort_arg));
    }
    let mapped = if mapped == "none" && !has_variant("none") {
        // The CLI cannot disable thinking. Clients such as DSH send "off" for
        // title requests; use the lowest effort the catalogue offers, or the
        // model's own default when it has no effort variants.
        match EFFORT_FALLBACK_ORDER
            .into_iter()
            .find(|level| has_variant(level))
        {
            Some(level) => level,
            None => return Ok((canonical.to_owned(), None)),
        }
    } else if suffix_level.is_none_or(|level| level != mapped) && !has_variant(mapped) {
        return Err(GatewayError::BadRequest(format!(
            "model {model} does not offer reasoning effort {mapped}"
        )));
    } else {
        mapped
    };
    let effort_arg = match suffix_level {
        Some(level) if level == mapped => None,
        _ => Some(mapped),
    };
    let model_arg = if effort_arg.is_some() {
        base
    } else {
        canonical.to_owned()
    };
    Ok((model_arg, effort_arg))
}

/// Flags for a folded model: the directory listed its effort variants as
/// aliases, so clamp the client's effort onto a level the model offers.
fn folded_model_flags(
    model: &crate::provider::ProviderModel,
    effort: Option<&str>,
) -> Result<(String, Option<&'static str>), GatewayError> {
    let mut levels: Vec<&'static str> = Vec::new();
    for alias in &model.aliases {
        if let (_, Some(level)) = agy::split_effort_suffix(alias)
            && !levels.contains(&level)
        {
            levels.push(level);
        }
    }
    levels.sort_by_key(|level| agy::effort_rank(level));
    let requested = match effort {
        Some(effort) => Some(cli_effort(effort)?),
        None => None,
    };
    if levels.is_empty() {
        return Ok((model.id.clone(), None));
    }
    let chosen = match requested {
        Some(requested) => levels
            .iter()
            .rev()
            .find(|level| agy::effort_rank(level) <= agy::effort_rank(requested))
            .copied()
            .unwrap_or(levels[0]),
        None if model.aliases.iter().any(|alias| alias == &model.id) => {
            // A bare variant is listed, so let the CLI use its own default.
            return Ok((model.id.clone(), None));
        }
        None => DEFAULT_EFFORT_PREFERENCE
            .iter()
            .find(|level| levels.contains(level))
            .copied()
            .unwrap_or(levels[0]),
    };
    // The CLI rejects `--effort` for the base id ("--effort is not supported
    // for model gemini-4-neon") and then silently falls back to its alias
    // default. Name the exact variant the directory lists instead, with no
    // --effort flag.
    let variant = model
        .aliases
        .iter()
        .find(|alias| {
            matches!(
                agy::split_effort_suffix(alias).1,
                Some(level) if level == chosen
            )
        })
        .cloned()
        .unwrap_or_else(|| model.id.clone());
    Ok((variant, None))
}
