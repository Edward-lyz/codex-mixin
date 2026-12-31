//! Serve Responses continuations only from this authorization's encrypted history.
//! The provider sees ordered input items, never an ID from a different account.
use super::*;
use crate::config::devices::history;
use crate::context::client_tools::{GrantCatalog, RESEND_SCOPE, is_inventory};
use crate::gateway::StreamedResponseOutput;
use crate::protocol::sse::SseDecoder;
use serde::{Deserialize, Serialize};

#[derive(Clone)]
pub(super) struct Anchor {
    pub owner: String,
    pub scope: String,
    // A native WebSocket frame has no HTTP snapshot to point at.
    pub request_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    model: String,
    // Normal full requests already have a byte-exact snapshot. A chained
    // request has only the new input on disk, so materialize that branch.
    source: Source,
    output: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
enum Source {
    Snapshot(String),
    Expanded(Vec<Value>),
}

pub(super) struct Turn {
    anchor: Anchor,
    model: String,
    source: Source,
}

fn items(input: Value) -> Result<Vec<Value>, GatewayError> {
    match input {
        Value::Array(items) => Ok(items),
        Value::String(text) => Ok(vec![json!({"role":"user","content":text})]),
        _ => Err(GatewayError::BadRequest(
            "invalid Responses continuation input".into(),
        )),
    }
}

fn expired() -> GatewayError {
    GatewayError::BadRequest(
        "unknown or expired previous_response_id. Resend the full input without previous_response_id".into(),
    )
}

/// A grant-owned response ID can restore conversation items, not the old
/// client's active tool directory. Make this distinction *before* joining
/// the two sources so native and translating fallback seats see one live scope.
fn join_grant_history(
    prior: &mut Vec<Value>,
    live: Vec<Value>,
    body: &Value,
    lite: bool,
) -> Result<(), GatewayError> {
    if prior.iter().any(is_inventory) {
        if lite
            && !body["tools"].is_array()
            && body["tool_choice"] != "none"
            && !live.iter().any(is_inventory)
        {
            return Err(GatewayError::BadRequest(RESEND_SCOPE.to_owned()));
        }
        // Drop archived declarations even when the new client switches out
        // of Lite. Keep calls, tool outputs, search results and messages.
        // The client's current declarations come after the preserved history.
        prior.retain(|item| !is_inventory(item));
    }
    prior.extend(live);
    Ok(())
}

impl Anchor {
    pub(super) async fn restore(
        &self,
        body: &mut Value,
        model: &str,
        lite: bool,
    ) -> Result<Option<GrantCatalog>, GatewayError> {
        if !body["previous_response_id"].is_null() {
            let previous = body["previous_response_id"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 512)
                .ok_or_else(expired)?;
            let key = format!("response:{previous}");
            // A generic Context archive records no per-key owner. Neither a
            // matching thread nor the currently installed keys authorize
            // replay. Only this grant's authenticated record can do so.
            let anchor = self.clone();
            let model = model.to_owned();
            let mut prior = tokio::task::spawn_blocking(move || {
                let load = |id: &str| {
                    history::get(&anchor.owner, &anchor.scope, id)
                        .map_err(|_| expired())?
                        .ok_or_else(expired)
                };
                let record: Record = serde_json::from_slice(&load(&key)?).map_err(|_| expired())?;
                if record.model != model {
                    return Err(expired());
                }
                let mut prior = match record.source {
                    Source::Snapshot(id) => {
                        let mut request: Value =
                            serde_json::from_slice(&load(&id)?).map_err(|_| expired())?;
                        items(request["input"].take())?
                    }
                    Source::Expanded(input) => input,
                };
                prior.extend(record.output);
                Ok::<_, GatewayError>(prior)
            })
            .await
            .map_err(anyhow::Error::from)??;
            // Keep the current declaration boundary outside the replay JSON. A
            // typed live window may contain additions and withdrawals of its own.
            let catalog = GrantCatalog::capture(body, lite);
            let live = items(body["input"].take())?;
            join_grant_history(&mut prior, live, body, lite)?;
            // Instructions, tool definitions and other request settings belong
            // to the new turn. Only the ordered input/output chain is inherited.
            body["input"] = Value::Array(prior);
            if let Some(fields) = body.as_object_mut() {
                fields.remove("previous_response_id");
            }
            return Ok(catalog);
        }
        Ok(None)
    }

    pub(super) async fn prepare(
        self,
        body: &mut Value,
        model: &str,
        lite: bool,
    ) -> Result<(Turn, Option<GrantCatalog>), GatewayError> {
        let chained = !body["previous_response_id"].is_null();
        let catalog = self.restore(body, model, lite).await?;
        let source = match &self.request_id {
            Some(id) if !chained => Source::Snapshot(id.clone()),
            _ => Source::Expanded(items(body["input"].clone())?),
        };
        Ok((
            Turn {
                anchor: self,
                model: model.to_owned(),
                source,
            },
            catalog,
        ))
    }

    pub(super) fn socket_turn(&self, model: &str, input: &[Value]) -> Turn {
        Turn {
            anchor: self.clone(),
            model: model.to_owned(),
            source: Source::Expanded(input.to_owned()),
        }
    }
}

impl Turn {
    pub(super) async fn record_socket(
        turn: Option<Self>,
        response: Option<&Value>,
        streamed: &[Value],
    ) {
        let (Some(turn), Some(response)) = (turn, response) else {
            return;
        };
        // Some native sockets send the output only in output_item.done events.
        if response["output"].as_array().is_none_or(Vec::is_empty) && !streamed.is_empty() {
            let mut complete = response.clone();
            complete["output"] = Value::Array(streamed.to_owned());
            turn.record(&complete).await;
        } else {
            turn.record(response).await;
        }
    }

    pub(super) async fn checkpoint(mut self, response: &Value) {
        // A compaction replaces the prefix instead of appending to it.
        self.source = Source::Expanded(Vec::new());
        self.record(response).await;
    }

    pub(super) async fn record(self, response: &Value) {
        let Some(id) = response["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 512)
        else {
            return;
        };
        // A completed empty output still anchors the entire request input.
        let Some(output) = response["output"].as_array() else {
            return;
        };
        if response["status"]
            .as_str()
            .is_some_and(|s| s != "completed")
        {
            return;
        }
        let key = format!("response:{id}");
        let record = Record {
            model: self.model,
            source: self.source,
            output: output.clone(),
        };
        let result = tokio::task::spawn_blocking(move || {
            let bytes = serde_json::to_vec(&record)?;
            history::put(&self.anchor.owner, &self.anchor.scope, &key, &bytes)
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            tracing::warn!("Responses continuation not persisted");
        }
    }

    pub(super) fn observe(self, mut stream: ResponseStream) -> ResponseStream {
        // Save the terminal result before passing completion to a client which
        // may immediately start its next turn. Never collect the complete SSE.
        Box::pin(async_stream::stream! {
            let mut turn = Some(self);
            let mut decoder = SseDecoder::default();
            let mut output = StreamedResponseOutput::default();
            while let Some(Ok(bytes)) = stream.next().await {
                if turn.is_some() {
                    for event in decoder.push(&bytes) {
                        let data = event.data.as_bytes();
                        if !event.data.contains("response.completed")
                            && !event.event.as_deref().is_some_and(|s| s == "response.completed" || s == "response.output_item.done")
                            && !event.data.contains("response.output_item.done") {
                            continue;
                        }
                        let Ok(mut payload) = serde_json::from_slice::<Value>(data) else { continue };
                        match payload["type"].as_str().or(event.event.as_deref()) {
                            Some("response.output_item.done") => output.observe(&payload, data.len()),
                            Some("response.completed") => {
                                let mut response = payload["response"].take();
                                if std::mem::take(&mut output).fill(&mut response).is_ok()
                                    && let Some(turn) = turn.take() {
                                    turn.record(&response).await;
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                    if decoder.remaining().len() > crate::provider::tunnel::FRAME {
                        turn = None;
                        decoder = SseDecoder::default();
                    }
                }
                yield Ok(bytes);
            }
        })
    }
}
