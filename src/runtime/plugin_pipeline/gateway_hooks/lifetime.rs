//! Per-round context and bounded, best-effort completion delivery. State
//! belongs to one installed plugin for one round, including its fallbacks.
use super::{GatewayHooks, MAX_EVENT_BYTES};
use crate::{
    error::GatewayError,
    protocol::{ResponseStream, sse::SseDecoder},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) struct Round {
    hooks: GatewayHooks,
    context: Value,
    request: Option<Value>,
    ended: bool,
}

impl GatewayHooks {
    pub(crate) fn observes_round(&self) -> bool {
        self.plugins("gateway.on_begin@1").next().is_some()
            || self.plugins("gateway.on_finish@1").next().is_some()
    }

    pub(crate) async fn begin(
        &mut self,
        mut context: Value,
        body: &mut Value,
    ) -> Result<Round, GatewayError> {
        context["request_id"] = json!(self.request_id);
        super::super::request_hook::ensure_body_size(body)?;
        for p in self.plugins("gateway.on_begin@1") {
            let mut input = context.clone();
            input["body"] = body.clone();
            let answer = self.call(p, "gateway.on_begin", input).await?;
            super::super::request_hook::apply_reply(p, "gateway.on_begin", body, &answer)?;
        }
        let request = self
            .plugins("gateway.on_finish@1")
            .next()
            .map(|_| body.clone());
        Ok(Round {
            hooks: self.clone(),
            context,
            request,
            ended: false,
        })
    }
}

impl Round {
    fn finish(&mut self, response: Option<Value>, success: bool) {
        if std::mem::replace(&mut self.ended, true) {
            return;
        }
        let Some(request) = self.request.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Ok(permit) = Arc::clone(&self.hooks.snapshot.finish_budget).try_acquire_owned() else {
            tracing::warn!("plugin completion capacity exceeded");
            return;
        };
        let hooks = self.hooks.clone();
        let mut context = self.context.take();
        context["success"] = json!(success);
        context["request"] = request;
        context["response"] = response.unwrap_or_default();
        // A terminal snapshot plus input may exceed the shared RPC limit.
        if !serde_json::to_vec(&context).is_ok_and(|bytes| bytes.len() <= MAX_EVENT_BYTES) {
            context["request"] = Value::Null;
            context["response"] = Value::Null;
            context["success"] = json!(false);
            context["truncated"] = json!(true);
        }
        runtime.spawn(async move {
            let _permit=permit;
            for plugin in hooks.plugins("gateway.on_finish@1"){
                if hooks.call(plugin,"gateway.on_finish",context.clone()).await.is_err(){
                    tracing::warn!(plugin_id=%plugin.manifest.id,"gateway completion delivery failed");
                }
            }
        });
    }

    pub(crate) fn observe(mut self, stream: ResponseStream) -> ResponseStream {
        if self.request.is_none() {
            return stream;
        }
        let mut decoder = SseDecoder::default();
        stream
            .inspect(move |chunk| {
                if self.ended {
                    return;
                }
                let Ok(bytes) = chunk else {
                    return;
                };
                if decoder.remaining().len().saturating_add(bytes.len()) > MAX_EVENT_BYTES {
                    self.finish(None, false);
                    return;
                }
                for event in decoder.push(bytes) {
                    let name = event.event.as_deref().unwrap_or("message");
                    if !matches!(
                        name,
                        "message"
                            | "response.completed"
                            | "response.failed"
                            | "response.incomplete"
                            | "error"
                    ) {
                        continue;
                    }
                    let Ok(mut value) = serde_json::from_str::<Value>(&event.data) else {
                        continue;
                    };
                    let kind = value["type"].as_str().unwrap_or(name);
                    if matches!(
                        kind,
                        "response.completed" | "response.failed" | "response.incomplete" | "error"
                    ) {
                        let success = kind == "response.completed"
                            && value["response"].is_object()
                            && value["response"]["status"]
                                .as_str()
                                .is_none_or(|s| s == "completed")
                            && value["response"]["error"].is_null();
                        self.finish(Some(value["response"].take()), success);
                        break;
                    }
                }
            })
            .boxed()
    }
}

impl Drop for Round {
    fn drop(&mut self) {
        self.finish(None, false);
    }
}
