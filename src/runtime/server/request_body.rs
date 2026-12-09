use axum::body::{Body, HttpBody};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::error::GatewayError;

pub(super) const MAX_REQUEST_BYTES: usize = 256 * 1024 * 1024;
const MEMORY_REQUEST_BYTES: usize = 8 * 1024 * 1024;
const INITIAL_BUFFER_CAP: usize = 64 * 1024;

pub(super) async fn parse_json(body: Body) -> Result<Value, GatewayError> {
    parse_json_with_limit(body, MAX_REQUEST_BYTES).await
}

async fn parse_json_with_limit(body: Body, max_bytes: usize) -> Result<Value, GatewayError> {
    // Keep typical JSON requests in memory to avoid filesystem and blocking-pool
    // overhead; spill oversized requests rather than buffering up to max_bytes.
    let hint = usize::try_from(body.size_hint().lower())
        .unwrap_or(0)
        .min(INITIAL_BUFFER_CAP)
        .min(max_bytes);
    let mut buffered = Vec::with_capacity(hint);
    let mut file: Option<tokio::fs::File> = None;
    let mut stream = body.into_data_stream();
    let mut received = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            tracing::warn!(%error, "failed to read HTTP request body");
            GatewayError::BadRequest("invalid or truncated request body".to_owned())
        })?;
        received = received
            .checked_add(chunk.len())
            .ok_or(GatewayError::PayloadTooLarge)?;
        if received > max_bytes {
            return Err(GatewayError::PayloadTooLarge);
        }
        if received <= MEMORY_REQUEST_BYTES {
            buffered.extend_from_slice(&chunk);
            continue;
        }
        if file.is_none() {
            let spill = tokio::task::spawn_blocking(tempfile::tempfile)
                .await
                .map_err(|error| GatewayError::Other(error.into()))??;
            let mut spill = tokio::fs::File::from_std(spill);
            spill.write_all(&buffered).await?;
            buffered = Vec::new();
            file = Some(spill);
        }
        if let Some(file) = file.as_mut() {
            file.write_all(&chunk).await?;
        }
    }
    let Some(mut file) = file else {
        return serde_json::from_slice(&buffered).map_err(GatewayError::Json);
    };
    file.flush().await?;
    file.seek(std::io::SeekFrom::Start(0)).await?;
    let file = file.into_std().await;
    tokio::task::spawn_blocking(move || serde_json::from_reader(std::io::BufReader::new(file)))
        .await
        .map_err(|error| GatewayError::Other(error.into()))?
        .map_err(GatewayError::Json)
}

// Only this lossless subset may use the translated planning path. Everything else
// stays in the native Messages adapter, including options we do not yet recognize.
pub(super) fn plain_coordinator_messages(body: &Value, chat: bool) -> bool {
    let Some(fields) = body.as_object() else {
        return false;
    };
    fields.keys().all(|key| match key.as_str() {
        "model" | "stream" | "messages" | "max_tokens" => true,
        "max_completion_tokens" | "stream_options" | "reasoning_effort" => chat,
        "system" => !chat,
        _ => false,
    }) && body.get("stream_options").is_none_or(|options| {
        options
            .as_object()
            .is_some_and(|obj| obj.len() == 1 && options["include_usage"].is_boolean())
    }) && body.get("system").is_none_or(Value::is_string)
        && body["messages"].as_array().is_some_and(|messages| {
            messages.iter().all(|message| {
                message
                    .as_object()
                    .is_some_and(|obj| obj.keys().all(|k| matches!(k.as_str(), "role" | "content")))
                    && matches!(
                        message["role"].as_str(),
                        Some("user" | "assistant" | "developer" | "system")
                    )
                    && (message["content"].is_string()
                        || message["content"].as_array().is_some_and(|parts| {
                            parts.iter().all(|p| {
                                p.as_object().is_some_and(|obj| obj.len() == 2)
                                    && p["type"] == "text"
                                    && p["text"].is_string()
                            })
                        }))
            })
        })
}
