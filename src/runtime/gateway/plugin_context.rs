//! Project inbound facts for opt-in plugin callbacks. Never reconstruct these
//! values from upstream headers, rewritten prompts or the machine's own cwd.
use axum::http::HeaderMap;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{GatewayExecutor, UpstreamTarget};
use crate::gateway_access::{LOOPBACK_PEER_HEADER, bearer_token};

#[derive(Clone, Copy)]
pub(crate) enum ClientProtocol {
    Responses,
    Chat,
    Anthropic,
    Gemini,
}

impl GatewayExecutor {
    pub(super) fn plugin_client_context(
        &self,
        target: &UpstreamTarget,
        headers: &HeaderMap,
        body: &Value,
    ) -> Value {
        let (protocol, path) = match self.client_protocol {
            ClientProtocol::Responses => ("responses", "/v1/responses"),
            ClientProtocol::Chat => ("chat", "/v1/chat/completions"),
            ClientProtocol::Anthropic => ("anthropic", "/v1/messages"),
            ClientProtocol::Gemini => ("gemini", "/v1beta/models"),
        };
        let client = self.client_identity(headers);
        let key = bearer_token(headers).and_then(|value| self.config.gateway_key_identity(value));
        let lineage = Lineage::read(headers, body);
        // A shared session label supplied by two different clients must not
        // merge their conversations in a provider's keep-alive cache.
        let device_scope = headers
            .get(crate::gateway_access::DEVICE_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Uuid::parse_str(value).ok())
            .unwrap_or(Uuid::NAMESPACE_URL);
        let namespace = Uuid::new_v5(
            &device_scope,
            format!("mixin-plugin\0{}\0{}", key.map_or("", |(id, _)| id), client).as_bytes(),
        );
        let project = |name: &str| Uuid::new_v5(&namespace, name.as_bytes()).to_string();
        let root = lineage
            .root
            .as_deref()
            .or_else(|| target.routing.as_ref().map(|route| route.hash_key.as_str()));
        let session = root.map(project);
        let child = lineage.child.as_deref().filter(|id| Some(*id) != root);
        let parent = lineage.parent.as_deref().filter(|id| {
            child.is_some() && root.is_some() && Some(*id) != root && Some(*id) != child
        });
        json!({
            "provider_id":target.provider_id, "model_id":target.upstream_model_id,
            "protocol":protocol, "path":path, "stream":self.client_streaming,
            "agent":self.usage_agent(headers), "caller":client,
            "session":session, "subagent":child.map(project), "parent_subagent":parent.map(project),
            "kind":if lineage.spawned {"subagent"} else {""},
        })
    }

    pub(super) fn plugin_round_context(
        &self,
        headers: &HeaderMap,
        body: &Value,
        mut context: Value,
    ) -> Value {
        // Only the inbound adapter can set the peer marker. A loopback
        // reverse proxy is not evidence that the request belongs to the user.
        let forwarded = headers.keys().any(|name| {
            matches!(name.as_str(), "forwarded" | "via" | "x-real-ip")
                || name.as_str().starts_with("x-forwarded-")
        });
        let key = bearer_token(headers).and_then(|actual| {
            let (id, name) = self.config.gateway_key_identity(actual)?;
            // Imported legacy configs may have copied the key into a label.
            let public =
                |s: &str| s.len() <= 128 && !s.contains(actual) && !s.chars().any(char::is_control);
            Some((public(id) && public(name)).then(|| json!({"id":id,"name":name})))
        });
        let origin = if key.is_some() {
            "gateway-key"
        } else if headers.contains_key(LOOPBACK_PEER_HEADER) && !forwarded {
            "local"
        } else {
            "remote"
        };
        context["origin"] = json!(origin);
        context["key"] = key.flatten().unwrap_or_default();
        let (query, cwd) = client_text(body);
        context["query"] = json!(query);
        context["cwd"] = json!(cwd);
        context
    }
}

// The additional projection is a bounded hint; the original body remains
// available to the body grant and is never truncated or modified here.
fn client_text<'a>(body: &'a Value) -> (Option<&'a str>, Option<&'a str>) {
    let mut query = None;
    let mut cwd = None;
    let mut visit = |text: &'a str| {
        let text = text.trim();
        if text.starts_with("<environment_context>") || text.starts_with("# AGENTS.md instructions")
        {
            if cwd.is_none() {
                cwd = text
                    .rsplit_once("<cwd>")
                    .and_then(|(_, rest)| rest.split_once("</cwd>"))
                    .map(|(path, _)| path.trim())
                    .filter(|path| {
                        !path.is_empty()
                            && path.len() <= 4096
                            && !path.chars().any(char::is_control)
                    });
            }
        } else if query.is_none() && !text.is_empty() && !text.starts_with("<system-reminder>") {
            query = Some(&text[..text.floor_char_boundary(16 * 1024)]);
        }
        query.is_some() && cwd.is_some()
    };
    let input = &body["input"];
    if let Some(text) = input.as_str() {
        visit(text);
    } else if let Some(items) = input.as_array() {
        for item in items.iter().rev().filter(|item| item["role"] == "user") {
            let content = &item["content"];
            if let Some(text) = content.as_str() {
                if visit(text) {
                    break;
                }
            } else if let Some(parts) = content.as_array()
                && parts
                    .iter()
                    .rev()
                    .filter_map(|part| part["text"].as_str())
                    .any(&mut visit)
            {
                break;
            }
        }
    }
    (query, cwd)
}

#[derive(Default)]
struct Lineage {
    root: Option<String>,
    child: Option<String>,
    parent: Option<String>,
    spawned: bool,
}

impl Lineage {
    fn read(headers: &HeaderMap, body: &Value) -> Self {
        let header = |name: &'static str| headers.get(name).and_then(|h| h.to_str().ok());
        let metadata = &body["client_metadata"];
        let field = |name: &'static str| header(name).or_else(|| metadata[name].as_str());
        // Same bound as the Codex router's turn metadata. Tolerate unknown
        // clients without turning an optional context hint into a failure.
        let turn = field("x-codex-turn-metadata")
            .filter(|data| data.len() <= 64 * 1024)
            .and_then(|data| serde_json::from_str::<Value>(data).ok())
            .unwrap_or_default();
        let valid = |v: &str| !v.is_empty() && v.len() <= 512 && !v.chars().any(char::is_control);
        let label = |v: Option<&str>| v.filter(|s| valid(s)).map(str::to_owned);
        let session = header("session-id").or_else(|| header("session_id"));
        if header("x-claude-code-session-id").is_some()
            || header("x-claude-code-agent-id").is_some()
        {
            let child = label(header("x-claude-code-agent-id"));
            return Self {
                root: label(header("x-claude-code-session-id").or(session)),
                spawned: child.is_some(),
                child,
                parent: label(header("x-claude-code-parent-agent-id")),
            };
        }
        if let Some(parent) = label(header("x-opencode-parent-session-id")) {
            let child = label(header("x-opencode-session-id").or_else(|| header("x-session-id")));
            let root = label(header(crate::provider::OPENCODE_SESSION_HEADER).or(session))
                .or_else(|| Some(parent.clone()));
            if child
                .as_ref()
                .is_some_and(|v| v != &parent && Some(v) != root.as_ref())
            {
                return Self {
                    root,
                    child,
                    parent: Some(parent),
                    spawned: true,
                };
            }
            return Self {
                root,
                ..Self::default()
            };
        }
        let source = field("x-openai-subagent")
            .or_else(|| turn["thread_source"].as_str())
            .or_else(|| turn["turn_trigger"].as_str());
        let spawned = matches!(source, Some("collab_spawn" | "thread_spawn" | "agent_job"));
        let thread = label(
            field("thread-id")
                .or_else(|| metadata["thread_id"].as_str())
                .or_else(|| turn["thread_id"].as_str()),
        );
        let parent = label(
            field("x-codex-parent-thread-id")
                .or_else(|| metadata["parent_thread_id"].as_str())
                .or_else(|| turn["parent_thread_id"].as_str()),
        );
        let root = label(
            session
                .or_else(|| header(crate::provider::OPENCODE_SESSION_HEADER))
                .or_else(|| header("x-session-id"))
                .or_else(|| turn["session_id"].as_str()),
        );
        if spawned {
            Self {
                root: root.or_else(|| parent.clone()),
                child: thread,
                parent,
                spawned,
            }
        } else {
            Self {
                root: root.or(thread),
                ..Self::default()
            }
        }
    }
}
