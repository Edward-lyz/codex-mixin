//! A callback chain is pinned for a dispatch, including its replay. Metadata
//! decisions never receive the body or credentials. Body transforms are opt-in.
mod lifetime;
mod snapshots;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{PipelineSnapshot, SharedState};
use crate::error::GatewayError;
use crate::plugin_host::{LoadedPlugin, SHARED_SIDECAR_POOL};
use crate::protocol::{
    ResponseStream,
    sse::{SseDecoder, encode_event, encode_raw_event, response_failed_payload},
};

const HOOK_DEADLINE: Duration = Duration::from_secs(5);
// Reserve space in the 4 MiB sidecar frame for settings and framing.
const MAX_EVENT_BYTES: usize = 3 * 1024 * 1024;
// Share only a small, serializable scratch space between callbacks for one
// plugin in one request. Cancellation drops it with the last stream clone.
const MAX_ROUND_STATE: usize = 64 * 1024;

pub(super) fn usage_callbacks(
    root: &std::path::Path,
    plugins: &[LoadedPlugin],
) -> Vec<tokio::sync::mpsc::Sender<Arc<Value>>> {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return vec![];
    };
    plugins
        .iter()
        .filter(|p| {
            p.record.enabled
                && p.activation()
                    .is_ok_and(|a| a.accepted.contains("gateway.on_usage@1"))
        })
        .map(|plugin| {
            let p = plugin.clone();
            let root = root.to_owned();
            // Match the existing bounded observer lanes. A slow extension
            // must not stall token accounting or another extension.
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Arc<Value>>(256);
            handle.spawn(async move {
                while let Some(row) = rx.recv().await {
                    if SHARED_SIDECAR_POOL
                        .call_plugin_with_timeout(
                            &root,
                            &p,
                            "gateway.on_usage",
                            Arc::unwrap_or_clone(row),
                            HOOK_DEADLINE,
                        )
                        .await
                        .is_err()
                    {
                        tracing::debug!(plugin_id=%p.manifest.id,"usage notification failed");
                    }
                }
            });
            tx
        })
        .collect()
}

pub(super) fn is_active(plugin: &LoadedPlugin) -> bool {
    plugin.record.enabled
        && plugin.activation().is_ok_and(|a| {
            a.accepted.iter().any(|c| {
                matches!(
                    c.as_str(),
                    "gateway.on_begin@1"
                        | "gateway.on_finish@1"
                        | "gateway.on_attempt@1"
                        | "gateway.on_event@1"
                        | "gateway.on_response@1"
                        | "gateway.on_route@1"
                        | "gateway.on_account@1"
                        | "gateway.on_provider@1"
                        | "gateway.on_headers@1"
                )
            })
        })
}

#[derive(Clone)]
pub(crate) struct GatewayHooks {
    request_id: String,
    client: Arc<Value>,
    states: Arc<Mutex<BTreeMap<String, Value>>>,
    root: PathBuf,
    snapshot: Arc<PipelineSnapshot>,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AttemptDecision {
    #[default]
    Accept,
    Retry,
    Reject,
    Failover,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    #[serde(default)]
    decision: AttemptDecision,
}

impl GatewayHooks {
    pub(super) fn new(state: &SharedState) -> Self {
        Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            client: Arc::default(),
            states: Arc::default(),
            root: state.root.clone(),
            snapshot: state.current_snapshot(),
        }
    }

    fn plugins(&self, grant: &'static str) -> impl Iterator<Item = &LoadedPlugin> {
        self.snapshot
            .gateway_hooks
            .iter()
            .filter(move |p| p.allows(grant))
    }

    pub(crate) fn guards_attempt(&self) -> bool {
        self.plugins("gateway.on_attempt@1").next().is_some()
    }
    pub(crate) fn routes(&self) -> bool {
        self.plugins("gateway.on_route@1").next().is_some()
    }

    // Preserve ingress metadata across fallback and protocol conversion.
    // The request text, key label and project path stay with lifecycle grants.
    pub(crate) fn needs_client_context(&self) -> bool {
        self.observes_round()
            || self.wants_provider()
            || self.selects_account()
            || self.plugins("gateway.on_event@1").next().is_some()
            || self.plugins("gateway.on_response@1").next().is_some()
    }

    pub(crate) fn bind_client_context(&mut self, client: Value) {
        self.client = Arc::new(client);
    }

    pub(crate) fn client_context(&self) -> &Value {
        &self.client
    }

    async fn call(
        &self,
        plugin: &LoadedPlugin,
        method: &str,
        mut input: Value,
    ) -> Result<Value, GatewayError> {
        input["request_id"] = json!(self.request_id);
        if matches!(
            method,
            "gateway.on_account" | "gateway.on_event" | "gateway.on_response"
        ) {
            input["context"] = self.client_context().clone();
        }
        let state_error = || GatewayError::Upstream("gateway callback state unavailable".into());
        if let Some(state) = self
            .states
            .lock()
            .map_err(|_| state_error())?
            .get(&plugin.manifest.id)
        {
            input["state"] = state.clone();
        }
        let mut reply = SHARED_SIDECAR_POOL
            .call_plugin_with_timeout(&self.root, plugin, method, input, HOOK_DEADLINE)
            .await
            .map_err(|_| {
                GatewayError::Upstream(format!("plugin `{}` {method} failed", plugin.manifest.id))
            })?;
        if let Some(state) = reply
            .as_object_mut()
            .and_then(|reply| reply.remove("state"))
        {
            if serde_json::to_vec(&state)?.len() > MAX_ROUND_STATE {
                return Err(GatewayError::Upstream(
                    "gateway callback state too large".into(),
                ));
            }
            self.states
                .lock()
                .map_err(|_| state_error())?
                .insert(plugin.manifest.id.clone(), state);
        }
        Ok(reply)
    }

    pub(crate) async fn attempt(
        &self,
        provider: &str,
        model: &str,
        reported: Option<&str>,
        replayed: bool,
    ) -> Result<AttemptDecision, GatewayError> {
        let mut decision = AttemptDecision::Accept;
        for p in self.plugins("gateway.on_attempt@1") {
            let reply=self.call(p,"gateway.on_attempt",json!({"provider_id":provider,"model_id":model,"reported_model":reported,"replayed":replayed})).await?;
            let verdict = serde_json::from_value::<Decision>(reply)
                .map_err(|_| GatewayError::Upstream("invalid attempt decision".into()))?;
            match verdict.decision {
                AttemptDecision::Reject => return Ok(AttemptDecision::Reject),
                AttemptDecision::Failover => decision = AttemptDecision::Failover,
                AttemptDecision::Retry if decision == AttemptDecision::Accept => {
                    decision = AttemptDecision::Retry
                }
                _ => {}
            }
        }
        Ok(decision)
    }

    pub(crate) fn wants_provider(&self) -> bool {
        self.plugins("gateway.on_provider@1").next().is_some()
            || self.plugins("gateway.on_headers@1").next().is_some()
    }

    pub(crate) fn id(&self) -> &str {
        &self.request_id
    }

    pub(crate) async fn provider(
        &self,
        context: &Value,
        body: &mut Value,
    ) -> Result<axum::http::HeaderMap, GatewayError> {
        for p in self.plugins("gateway.on_provider@1") {
            super::request_hook::ensure_body_size(body)?;
            let mut input = context.clone();
            input["body"] = body.clone();
            let result = self.call(p, "gateway.on_provider", input).await?;
            super::request_hook::apply_reply(p, "gateway.on_provider", body, &result)?;
        }
        let mut headers = axum::http::HeaderMap::new();
        for p in self.plugins("gateway.on_headers@1") {
            let reply = self.call(p, "gateway.on_headers", context.clone()).await?;
            if reply == json!({}) {
                continue;
            }
            let invalid = || GatewayError::Forbidden("unapproved plugin header".into());
            let fields = reply["headers"].as_object().ok_or_else(invalid)?;
            // Only names reserved for plugin metadata may cross this boundary.
            // Never expose inbound credentials, proxy controls or signed headers.
            for (name, value) in fields {
                if !name.starts_with("x-mixin-")
                    || name.len() > 80
                    || headers.len() >= 16
                    || headers.contains_key(name)
                {
                    return Err(invalid());
                }
                let key =
                    axum::http::HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
                let text = value
                    .as_str()
                    .filter(|v| v.len() <= 1024)
                    .ok_or_else(invalid)?;
                headers.insert(
                    key,
                    axum::http::HeaderValue::from_str(text).map_err(|_| invalid())?,
                );
            }
        }
        Ok(headers)
    }

    async fn account_ref(&self, p: &LoadedPlugin, provider: &str) -> Result<String, GatewayError> {
        let mut account = provider.to_owned();
        if let Some(owner) = self
            .snapshot
            .enabled_plugins
            .values()
            .find(|x| x.record.mixin_provider_id.as_deref() == Some(provider))
            && let Some(purpose) = owner
                .manifest
                .capabilities
                .provider
                .as_ref()
                .and_then(|cap| cap.credential_purpose.as_deref())
            && let Ok(key) = owner.credential_key(purpose)
        {
            let root = self.root.clone();
            let id = owner.manifest.id.clone();
            account = tokio::task::spawn_blocking(move || {
                let snapshot = crate::plugin_host::store::credential_snapshot(&root, &id, &key)?;
                Ok::<_, anyhow::Error>(crate::plugin_host::store::checkin_account_ref(
                    &id, &key, &snapshot,
                ))
            })
            .await
            .map_err(|_| GatewayError::Upstream("account projection unavailable".into()))?
            .map_err(GatewayError::Other)?;
        }
        let activation = p.activation().map_err(GatewayError::Other)?;
        let digest = crate::plugin_host::sha256_hex(
            format!("account\0{}\0{}", activation.install_revision, account).as_bytes(),
        );
        Ok(format!("acct_{}", &digest[..32]))
    }

    pub(crate) fn selects_account(&self) -> bool {
        self.plugins("gateway.on_account@1").next().is_some()
    }

    pub(crate) async fn select_account(
        &self,
        provider: &str,
        model: &str,
        seats: &[Value],
    ) -> Result<Option<String>, GatewayError> {
        let mut selected: Option<String> = None;
        for p in self.plugins("gateway.on_account@1") {
            let account_ref = self.account_ref(p, provider).await?;
            let activation = p.activation().map_err(GatewayError::Other)?;
            let mut options = seats.to_vec();
            let mut choices = std::collections::HashMap::new();
            for seat in &mut options {
                let internal = seat["account_ref"]
                    .as_str()
                    .ok_or_else(|| GatewayError::Upstream("invalid account reference".into()))?
                    .to_owned();
                // Routing plugins see an installation-bound identifier only.
                // The provider's real seat identifier stays inside its own envelope.
                let digest = crate::plugin_host::sha256_hex(
                    format!("account\0{}\0{}", activation.install_revision, internal).as_bytes(),
                );
                let external = format!("acct_{}", &digest[..32]);
                seat["account_ref"] = json!(external);
                if seat["enabled"] == true {
                    choices.insert(external, internal);
                }
            }
            let reply=self.call(p,"gateway.on_account",json!({"provider_id":provider,"model_id":model,"account_ref":account_ref,"seats":options})).await?;
            if reply["skip"] == true {
                return Err(GatewayError::Upstream(
                    "provider skipped by account policy".into(),
                ));
            }
            if !reply.is_object() || reply.get("skip").is_some_and(|v| !v.is_boolean()) {
                return Err(GatewayError::Upstream("invalid account decision".into()));
            }
            if let Some(reference) = reply.get("account_ref") {
                let value = reference
                    .as_str()
                    .and_then(|id| choices.remove(id))
                    .ok_or_else(|| {
                        GatewayError::Forbidden("account not offered to this plugin".into())
                    })?;
                if selected.as_ref().is_some_and(|other| other != &value) {
                    return Err(GatewayError::Forbidden(
                        "conflicting account selections".into(),
                    ));
                }
                selected = Some(value);
            }
        }
        Ok(selected)
    }

    pub(crate) async fn order(
        &self,
        source: &str,
        backups: &[String],
        slots: &mut [usize],
        seats: &[Value],
    ) -> Result<(), GatewayError> {
        for p in self.plugins("gateway.on_route@1") {
            let candidates: Vec<_> = slots
                .iter()
                .map(|&i| {
                    if i == 0 {
                        source
                    } else {
                        backups[i - 1].as_str()
                    }
                })
                .collect();
            let mut ordered: Vec<_> = slots.iter().map(|&i| seats[i].clone()).collect();
            for seat in &mut ordered {
                if let Some(provider) = seat["provider_id"].as_str() {
                    seat["account_ref"] = json!(self.account_ref(p, provider).await?);
                }
            }
            let reply = self
                .call(
                    p,
                    "gateway.on_route",
                    json!({"source":source,"candidates":candidates,"seats":ordered}),
                )
                .await?;
            if reply == json!({}) {
                continue;
            }
            let order: Vec<usize> = serde_json::from_value(reply["order"].clone())
                .map_err(|_| GatewayError::Upstream("invalid route order".into()))?;
            let mut sorted = order.clone();
            sorted.sort_unstable();
            if !sorted.into_iter().eq(0..slots.len()) {
                return Err(GatewayError::Upstream(
                    "route must permute configured targets".into(),
                ));
            }
            let original = slots.to_vec();
            for (slot, index) in slots.iter_mut().zip(order) {
                *slot = original[index];
            }
        }
        Ok(())
    }

    async fn transform(
        &self,
        provider: &str,
        model: &str,
        mut body: Value,
        request_id: &str,
    ) -> Result<Option<Value>, GatewayError> {
        let kind = body["type"].as_str().unwrap_or_default().to_owned();
        for (grant, method) in [
            ("gateway.on_event@1", "gateway.on_event"),
            ("gateway.on_response@1", "gateway.on_response"),
        ] {
            let whole = method == "gateway.on_response";
            if whole
                && !matches!(
                    kind.as_str(),
                    "response.completed" | "response.failed" | "response.incomplete"
                )
            {
                continue;
            }
            for plugin in self.plugins(grant) {
                let current = if whole { &body["response"] } else { &body };
                let reply = self.call(plugin, method, json!({
                    "provider_id":provider,"model_id":model,"request_id":request_id,"body":current
                })).await?;
                if reply == json!({}) {
                    continue;
                }
                // Only the host can turn a successful terminal event into a
                // failure. Never propagate arbitrary error text from a plugin.
                if kind == "response.completed"
                    && body["response"]["status"]
                        .as_str()
                        .is_none_or(|s| s == "completed")
                    && reply == json!({"fail":"empty_reply"})
                {
                    return Ok(Some(response_failed_payload(
                        body["response"]["id"].as_str().map(str::to_owned),
                        Some(body["response"]["model"].as_str().unwrap_or(model)),
                        "Upstream returned no visible reply or tool call",
                        "empty_reply",
                    )));
                }
                if !whole && reply == json!({"drop":true}) {
                    return Ok(None);
                }
                let mut updated = reply
                    .get("body")
                    .filter(|v| v.is_object())
                    .ok_or_else(|| GatewayError::Upstream("invalid stream replacement".into()))?
                    .clone();
                if whole {
                    if updated["id"] != body["response"]["id"]
                        || updated["status"] != body["response"]["status"]
                    {
                        return Err(GatewayError::Upstream("invalid response identity".into()));
                    }
                    body["response"] = updated;
                } else {
                    if updated["type"] != body["type"]
                        || updated["response"]["id"] != body["response"]["id"]
                        || updated["response"]["status"] != body["response"]["status"]
                    {
                        return Err(GatewayError::Upstream("invalid stream event type".into()));
                    }
                    std::mem::swap(&mut body, &mut updated);
                }
            }
        }
        Ok(Some(body))
    }

    pub(crate) fn wrap(
        self,
        mut stream: ResponseStream,
        provider: &str,
        model: &str,
    ) -> ResponseStream {
        if self.plugins("gateway.on_event@1").next().is_none()
            && self.plugins("gateway.on_response@1").next().is_none()
        {
            return stream;
        }
        let provider = provider.to_owned();
        let model = model.to_owned();
        async_stream::stream! {
            let mut decoder=SseDecoder::default();
            let mut snapshots=self.plugins("gateway.on_event@1").next().map(|_|snapshots::Snapshots::default());
            let mut terminal=false;
            'read: while let Some(Ok(chunk))=stream.next().await {
                if decoder.remaining().len().saturating_add(chunk.len())>MAX_EVENT_BYTES {break;}
                for event in decoder.push(&chunk) {
                    let event_name=event.event.as_deref().unwrap_or("message");
                    let Ok(mut body)=serde_json::from_str::<Value>(&event.data) else {
                        yield Ok(encode_raw_event(event_name,&event.data));continue;
                    };
                    let end=matches!(body["type"].as_str().unwrap_or(event_name),"response.completed"|"response.incomplete"|"response.failed"|"error");
                    let delta=snapshots.as_ref().and_then(|s|s.prepare(&mut body));
                    let transformed=self.transform(&provider,&model,body,&self.request_id).await;
                    if let (Some(state),Some(delta),Ok(value))=(&mut snapshots,delta,&transformed)
                        && !state.record(delta,value.as_ref()){break 'read;}
                    match transformed {
                        Ok(Some(value))=>match encode_event(
                            if end && value["type"] == "response.failed" { "response.failed" } else { event_name },
                            &value,
                        ) {
                            Ok(bytes)=>{yield Ok(bytes);if end {terminal=true;break 'read;}},
                            Err(_)=>break 'read,
                        },
                        Ok(None) if !end=>{},
                        Ok(None)|Err(_)=>break 'read,
                    }
                }
            }
            if !terminal {
                let failure=response_failed_payload(None,Some(&model),"response hook failed","plugin_error");
                yield Ok(encode_raw_event("response.failed",&failure.to_string()));
            }
        }.boxed()
    }
}
