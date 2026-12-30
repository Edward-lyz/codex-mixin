//! Serve Responses continuations only from this authorization's encrypted history.
//! The provider sees ordered input items, never an ID from a different account.
use super::*;
use crate::config::devices::history;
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
        "unknown or expired previous_response_id; resend the full input".into(),
    )
}

impl Anchor {
    async fn previous(&self, id: &str, model: &str) -> Result<Option<Vec<Value>>, GatewayError> {
        let key = format!("response:{id}");
        let anchor = self.clone();
        let model = model.to_owned();
        tokio::task::spawn_blocking(move || {
            let load =
                |id: &str| history::get(&anchor.owner, &anchor.scope, id).map_err(|_| expired());
            let Some(bytes) = load(&key)? else {
                return Ok(None);
            };
            let record: Record = serde_json::from_slice(&bytes).map_err(|_| expired())?;
            if record.model != model {
                return Err(expired());
            }
            let mut prior = match record.source {
                Source::Snapshot(id) => {
                    let bytes = load(&id)?.ok_or_else(expired)?;
                    let mut request: Value =
                        serde_json::from_slice(&bytes).map_err(|_| expired())?;
                    items(request["input"].take())?
                }
                Source::Expanded(input) => input,
            };
            prior.extend(record.output);
            Ok(Some(prior))
        })
        .await
        .map_err(anyhow::Error::from)?
    }

    async fn legacy_input(
        &self,
        state: &AppState,
        headers: &HeaderMap,
        body: &Value,
        id: &str,
    ) -> Result<Vec<Value>, GatewayError> {
        // Only a genuine miss may consult the old archive. Device grants,
        // anonymous sessions and damaged records cannot use this path.
        let engine = state
            .gateway
            .context_engine()
            .filter(|engine| engine.is_enabled())
            .ok_or_else(expired)?;
        if headers.contains_key(super::remote::DEVICE_HEADER) {
            return Err(expired());
        }
        let session =
            crate::gateway::explicit_context_session(state.gateway.as_ref(), headers, body)
                .map_err(|_| expired())?
                .ok_or_else(expired)?;
        let owner = self.owner.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            if !history::active_key(&owner).map_err(|_| expired())? {
                return Err(expired());
            }
            engine
                .legacy_input(&owner, &session, &id)
                .map_err(|_| expired())
        })
        .await
        .map_err(anyhow::Error::from)?
    }

    pub(super) async fn restore(
        &self,
        state: &AppState,
        headers: &HeaderMap,
        body: &mut Value,
        model: &str,
    ) -> Result<(), GatewayError> {
        if !body["previous_response_id"].is_null() {
            let previous = body["previous_response_id"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 512)
                .ok_or_else(expired)?;
            let mut prior = match self.previous(previous, model).await? {
                Some(prior) => prior,
                None => self.legacy_input(state, headers, body, previous).await?,
            };
            prior.extend(items(body["input"].take())?);
            // Instructions, tool definitions and other request settings belong
            // to the new turn. Only the ordered input/output chain is inherited.
            body["input"] = Value::Array(prior);
            if let Some(fields) = body.as_object_mut() {
                fields.remove("previous_response_id");
            }
        }
        Ok(())
    }

    pub(super) async fn prepare(
        self,
        state: &AppState,
        headers: &HeaderMap,
        body: &mut Value,
        model: &str,
    ) -> Result<Turn, GatewayError> {
        let chained = !body["previous_response_id"].is_null();
        self.restore(state, headers, body, model).await?;
        let source = match &self.request_id {
            Some(id) if !chained => Source::Snapshot(id.clone()),
            _ => Source::Expanded(items(body["input"].clone())?),
        };
        Ok(Turn {
            anchor: self,
            model: model.to_owned(),
            source,
        })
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
