use crate::config::{
    FUSION_MODEL_PREFIX, FailoverRoute, FusionProfile, LEGACY_FUSION_MODEL_PREFIX,
};
use crate::error::GatewayError;
use crate::provider::{AUTO_REVIEW_MODEL_ID, ProviderRegistry};
use crate::upstream::BoundResponsesEndpoint;

pub(crate) const AUTO_REVIEW_MODEL_SLUG: &str = AUTO_REVIEW_MODEL_ID;

/// Only route identity is decoded. Clients keep the exact ID they selected.
pub(super) fn virtual_route_id(model: &str) -> Option<String> {
    let decoded = crate::provider::unflatten_model_id(model);
    let entry = decoded.as_deref().unwrap_or(model);
    entry
        .strip_prefix(FUSION_MODEL_PREFIX)
        .or_else(|| entry.strip_prefix(LEGACY_FUSION_MODEL_PREFIX))
        .map(str::to_owned)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ResolvedModelRoute {
    Fusion {
        profile_id: String,
    },
    Provider {
        catalog_slug: String,
        provider_id: String,
        upstream_model_id: String,
        native_responses: Option<Box<BoundResponsesEndpoint>>,
        failover_entry: Option<String>,
    },
}

impl ResolvedModelRoute {
    pub(super) fn with_failover_entry(mut self, entry: String) -> Self {
        if let Self::Provider { failover_entry, .. } = &mut self {
            *failover_entry = Some(entry);
        }
        self
    }

    pub(crate) fn native_responses(&self) -> Option<(&BoundResponsesEndpoint, &str)> {
        match self {
            Self::Provider {
                native_responses: Some(endpoint),
                upstream_model_id,
                ..
            } => Some((endpoint, upstream_model_id)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ModelRouter<'a> {
    fusion_profiles: &'a [FusionProfile],
    failover_routes: &'a [FailoverRoute],
    providers: &'a ProviderRegistry,
}

impl<'a> ModelRouter<'a> {
    pub(crate) fn new(
        fusion_profiles: &'a [FusionProfile],
        failover_routes: &'a [FailoverRoute],
        providers: &'a ProviderRegistry,
    ) -> Self {
        Self {
            fusion_profiles,
            failover_routes,
            providers,
        }
    }

    pub(super) fn has_review_mapping(self, model: &str) -> bool {
        model.eq_ignore_ascii_case(AUTO_REVIEW_MODEL_SLUG)
            && self.providers.providers().iter().any(|provider| {
                provider.definition().enabled && provider.definition().auto_review_model.is_some()
            })
    }

    pub(crate) fn resolve(self, model: &str) -> Result<ResolvedModelRoute, GatewayError> {
        if let Some(profile_id) = virtual_route_id(model) {
            // Resolve the primary target here; the request plan retains the
            // named entry so execution selects its own fallback chain.
            if let Some(route) = self
                .failover_routes
                .iter()
                .find(|route| route.id.as_ref() == Some(&profile_id))
            {
                return self.resolve(&route.source);
            }
            if self
                .fusion_profiles
                .iter()
                .any(|profile| profile.id == profile_id)
            {
                return Ok(ResolvedModelRoute::Fusion { profile_id });
            }
            return Err(GatewayError::Other(
                crate::error::ModelUnavailable(format!("unknown model route: {model}")).into(),
            ));
        }
        if let Some(resolved) = self.providers.resolve(model) {
            return Ok(ResolvedModelRoute::Provider {
                catalog_slug: model.to_owned(),
                provider_id: resolved.provider.id().to_owned(),
                upstream_model_id: resolved.upstream_model_id.to_owned(),
                native_responses: None,
                failover_entry: None,
            });
        }
        if model.eq_ignore_ascii_case(AUTO_REVIEW_MODEL_SLUG)
            && let Some(resolved) = self
                .providers
                .resolve_auxiliary_model(AUTO_REVIEW_MODEL_SLUG)
        {
            return Ok(ResolvedModelRoute::Provider {
                catalog_slug: resolved.catalog_slug.to_owned(),
                provider_id: resolved.provider.id().to_owned(),
                upstream_model_id: resolved.upstream_model_id.to_owned(),
                native_responses: None,
                failover_entry: None,
            });
        }
        if self.has_review_mapping(model) {
            return Err(GatewayError::BadRequest(
                "configured Codex review model is unavailable".to_owned(),
            ));
        }
        if let Some(known) = self.providers.resolve_known(model) {
            let reason = if !known.provider.definition().enabled {
                "provider is disabled"
            } else if known.model.is_none() {
                "model is currently unavailable"
            } else {
                "model is not routable"
            };
            return Err(GatewayError::Other(
                crate::error::ModelUnavailable(format!(
                    "model {model} is not available: provider {} {reason}",
                    known.provider.id()
                ))
                .into(),
            ));
        }
        Err(GatewayError::Other(
            crate::error::ModelUnavailable(format!("unknown model slug: {model}")).into(),
        ))
    }
}

const CODEX_PARENT_THREAD_ID: &str = "x-codex-parent-thread-id";

/// Derive the per-session upstream routing (cache namespace) from the client
/// headers and body, mirroring how the official client keys its sessions.
pub(crate) fn stable_session_routing(
    headers: &axum::http::HeaderMap,
    body: &serde_json::Value,
) -> Result<Option<super::UpstreamRouting>, GatewayError> {
    let read_header = |header_name: &'static str| -> Result<Option<&str>, GatewayError> {
        let Some(value) = headers.get(header_name) else {
            return Ok(None);
        };
        let value = value.to_str().map_err(|error| {
            GatewayError::BadRequest(format!("invalid {header_name} header: {error}"))
        })?;
        Ok((!value.is_empty()).then_some(value))
    };
    let thread_id = read_header("thread-id")?;
    // The device credential is removed at ingress. Scope body-derived session
    // keys as well as thread/parent IDs so equal prompts on paired machines
    // cannot share a mutable archive or backend affinity.
    let device = read_header(crate::gateway_access::DEVICE_HEADER)?
        .and_then(|value| uuid::Uuid::parse_str(value).ok());
    let namespace = device.unwrap_or(uuid::Uuid::NAMESPACE_URL);
    let x_session_id = read_header("x-session-id")?;
    let session_id = match read_header(crate::provider::SESSION_HEADER)? {
        Some(value) => Some(value),
        None => read_header(crate::provider::SESSION_HEADER_ALIAS)?,
    };
    let opencode_session = read_header(crate::provider::OPENCODE_SESSION_HEADER)?;
    // WebSocket turns carry the parent only in client_metadata.
    let parent_thread_id = match read_header(CODEX_PARENT_THREAD_ID)? {
        Some(parent) => Some(parent),
        None => body
            .get("client_metadata")
            .and_then(|metadata| metadata.get(CODEX_PARENT_THREAD_ID))
            .and_then(serde_json::Value::as_str)
            .filter(|parent| !parent.is_empty()),
    };
    let prompt_cache_key = match body.get("prompt_cache_key") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(value)) if !value.is_empty() => Some(value.as_str()),
        Some(serde_json::Value::String(_)) => None,
        Some(_) => {
            return Err(GatewayError::BadRequest(
                "prompt_cache_key must be a string".to_owned(),
            ));
        }
    };

    if let Some(thread_id) = thread_id {
        // A Mixin peer already folded prompt_cache_key into these opaque
        // identifiers. Re-scope them to this device without mixing in the
        // raw body key or unscoped client_metadata a second time.
        if device.is_some()
            && headers
                .get(crate::provider::remote::ROUTE_HEADER)
                .is_some_and(|v| v == "1")
        {
            let parent = read_header(CODEX_PARENT_THREAD_ID)?.unwrap_or(thread_id);
            return Ok(Some(super::UpstreamRouting {
                session_id: thread_id.to_owned(),
                hash_key: uuid::Uuid::new_v5(&namespace, parent.as_bytes()).to_string(),
                context_hash_key: uuid::Uuid::new_v5(&namespace, thread_id.as_bytes()).to_string(),
                derived: false,
            }));
        }
        // Upstreams with session affinity pick the backend account from this
        // key, and opaque reasoning only decrypts on the account that produced
        // it. Forked subagents, reviews and compactions replay the parent's
        // history, so they share the root thread's key instead of deriving
        // their own.
        let affinity_thread = parent_thread_id.unwrap_or(thread_id);
        let mut cache_namespace = format!("thread-id\0{affinity_thread}");
        let mut context_namespace = format!("thread-id\0{thread_id}");
        if let Some(prompt_cache_key) = prompt_cache_key
            && Some(prompt_cache_key) != session_id
            && Some(prompt_cache_key) != x_session_id
            && Some(prompt_cache_key) != opencode_session
        {
            for namespace in [&mut cache_namespace, &mut context_namespace] {
                namespace.push_str("\0prompt-cache-key\0");
                namespace.push_str(prompt_cache_key);
            }
        }
        return Ok(Some(super::UpstreamRouting {
            session_id: thread_id.to_owned(),
            hash_key: uuid::Uuid::new_v5(&namespace, cache_namespace.as_bytes()).to_string(),
            // Backend affinity is shared; mutable archives belong to each thread.
            context_hash_key: uuid::Uuid::new_v5(&namespace, context_namespace.as_bytes())
                .to_string(),
            derived: false,
        }));
    }

    let explicit = opencode_session
        .or(prompt_cache_key)
        .or(x_session_id)
        .or(session_id)
        .map(str::to_owned)
        .or_else(|| claude_metadata_session(body));
    let derived = explicit.is_none();
    let Some(session_id) = explicit.or_else(|| derived_conversation_session(headers, body)) else {
        return Ok(None);
    };
    let hash_key = uuid::Uuid::new_v5(&namespace, session_id.as_bytes()).to_string();
    let session_id = if device.is_some() {
        hash_key.clone()
    } else {
        session_id
    };
    Ok(Some(super::UpstreamRouting {
        context_hash_key: hash_key.clone(),
        hash_key,
        session_id,
        derived,
    }))
}

/// Characters of the first user message that feed a derived conversation identity.
const CONVERSATION_ANCHOR_CHARS: usize = 1024;

/// Session identity for callers that send no session header. API clients
/// resend the whole conversation on every turn, so its first user message
/// names the conversation across turns. The system prompt stays out of the
/// key because it often carries timestamps; the context engine already forks
/// archives per persona. The key is salted with the caller's credential so
/// two API keys never share a conversation, upstream affinity or archive.
/// Covers Responses (`input`), Messages (`messages`) and Gemini (`contents`)
/// bodies; None when no user text exists.
fn derived_conversation_session(
    headers: &axum::http::HeaderMap,
    body: &serde_json::Value,
) -> Option<String> {
    use serde_json::Value;

    let items = body
        .get("input")
        .or_else(|| body.get("messages"))
        .or_else(|| body.get("contents"))?;
    let mut anchor = String::new();
    match items {
        Value::String(text) => push_text(&mut anchor, &Value::String(text.clone())),
        Value::Array(items) => {
            // A replayed compaction checkpoint is bound to the session that
            // issued it. Deriving a new identity would make it unreadable.
            if items
                .iter()
                .any(crate::context::checkpoint::is_checkpoint_item)
            {
                return None;
            }
            let first_user = items
                .iter()
                .find(|item| item.get("role").and_then(Value::as_str) == Some("user"))?;
            push_text(
                &mut anchor,
                first_user
                    .get("content")
                    .or_else(|| first_user.get("parts"))?,
            );
        }
        _ => return None,
    }
    if anchor.trim().is_empty() {
        return None;
    }
    for credential in ["authorization", "x-api-key", "x-goog-api-key"] {
        if let Some(value) = headers.get(credential) {
            anchor.push('\0');
            anchor.push_str(&String::from_utf8_lossy(value.as_bytes()));
        }
    }
    Some(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, anchor.as_bytes()).to_string())
}

/// Appends the text of a string, a block array, or one block, up to the
/// anchor budget and ignoring non-text blocks.
fn push_text(anchor: &mut String, value: &serde_json::Value) {
    let remaining = CONVERSATION_ANCHOR_CHARS.saturating_sub(anchor.chars().count());
    if remaining == 0 {
        return;
    }
    match value {
        serde_json::Value::String(text) => anchor.extend(text.chars().take(remaining)),
        serde_json::Value::Array(blocks) => {
            for block in blocks {
                push_text(anchor, block);
            }
        }
        serde_json::Value::Object(block) => {
            if let Some(text) = block.get("text") {
                push_text(anchor, text);
            }
        }
        _ => {}
    }
}

fn claude_metadata_session(body: &serde_json::Value) -> Option<String> {
    let user_id = body.pointer("/metadata/user_id")?.as_str()?;
    // Claude Code has shipped both a structured user_id string and the older
    // user_*_account_*_session_UUID form. Ordinary Anthropic user IDs are not
    // session identities and must not merge conversations.
    let id = if user_id.starts_with('{') {
        let metadata: serde_json::Value = serde_json::from_str(user_id).ok()?;
        uuid::Uuid::parse_str(metadata.get("session_id")?.as_str()?).ok()?
    } else {
        if !user_id.starts_with("user_") {
            return None;
        }
        uuid::Uuid::parse_str(user_id.rsplit_once("_session_")?.1).ok()?
    };
    Some(id.to_string())
}

pub(super) fn is_codex_thread_title(
    headers: &axum::http::HeaderMap,
    body: &serde_json::Value,
) -> Result<bool, crate::error::GatewayError> {
    const METADATA_HEADER: &str = "x-codex-turn-metadata";
    const MAX_METADATA_BYTES: usize = 64 * 1024;
    let raw = if let Some(value) = body
        .get("client_metadata")
        .and_then(|metadata| metadata.get(METADATA_HEADER))
    {
        Some(value.as_str().ok_or_else(|| {
            crate::error::GatewayError::BadRequest(
                "Codex turn metadata must be a JSON string".to_owned(),
            )
        })?)
    } else {
        headers
            .get(METADATA_HEADER)
            .map(|value| {
                value.to_str().map_err(|_| {
                    crate::error::GatewayError::BadRequest(
                        "Codex turn metadata must be UTF-8".to_owned(),
                    )
                })
            })
            .transpose()?
    };
    let Some(raw) = raw else {
        return Ok(false);
    };
    if raw.len() > MAX_METADATA_BYTES {
        return Err(crate::error::GatewayError::BadRequest(
            "Codex turn metadata exceeds 64 KiB".to_owned(),
        ));
    }
    let metadata: serde_json::Value = serde_json::from_str(raw).map_err(|error| {
        crate::error::GatewayError::BadRequest(format!("invalid Codex turn metadata: {error}"))
    })?;
    Ok(["thread_source", "turn_trigger"].iter().any(|field| {
        metadata.get(*field).and_then(serde_json::Value::as_str) == Some("thread_title")
    }))
}
