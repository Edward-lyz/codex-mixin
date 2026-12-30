use axum::body::{Body, HttpBody};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::error::GatewayError;

pub(super) const MAX_REQUEST_BYTES: usize = 256 * 1024 * 1024;
pub(super) const MEMORY_REQUEST_BYTES: usize = 8 * 1024 * 1024;
const INITIAL_BUFFER_CAP: usize = 64 * 1024;

pub(super) async fn parse_json(body: Body) -> Result<Value, GatewayError> {
    parse_json_with_limit(body, MAX_REQUEST_BYTES).await
}

pub(super) async fn parse_json_with_limit(
    body: Body,
    max_bytes: usize,
) -> Result<Value, GatewayError> {
    // Keep typical JSON requests in memory to avoid filesystem and blocking-pool
    // overhead; spill oversized requests rather than buffering up to max_bytes.
    let lower = body.size_hint().lower();
    // A known large request will spill anyway. Don't allocate an in-memory
    // prefix for it, or open a file until the first data arrives.
    let spill_from_start = max_bytes > MEMORY_REQUEST_BYTES && lower > MEMORY_REQUEST_BYTES as u64;
    let mut buffered = if spill_from_start {
        Vec::new()
    } else {
        Vec::with_capacity((lower as usize).min(INITIAL_BUFFER_CAP).min(max_bytes))
    };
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
        if chunk.is_empty() {
            continue;
        }
        if !spill_from_start && received <= MEMORY_REQUEST_BYTES {
            // Avoid doubling past the spill threshold on an uneven chunk boundary.
            if received > buffered.capacity() && buffered.capacity() > MEMORY_REQUEST_BYTES / 2 {
                buffered.reserve_exact(MEMORY_REQUEST_BYTES.min(max_bytes) - buffered.len());
            }
            buffered.extend_from_slice(&chunk);
            continue;
        }
        let writer = if let Some(writer) = file.as_mut() {
            writer
        } else {
            // Unknown-length bodies may already have a full prefix. Move it
            // into the file-creation task instead of copying it into Tokio's
            // second write buffer.
            let prefix = std::mem::take(&mut buffered);
            let spill = tokio::task::spawn_blocking(move || {
                let mut spill = tempfile::tempfile()?;
                std::io::Write::write_all(&mut spill, &prefix)?;
                Ok::<_, std::io::Error>(spill)
            })
            .await
            .map_err(|error| GatewayError::Other(error.into()))??;
            file.insert(tokio::fs::File::from_std(spill))
        };
        writer.write_all(&chunk).await?;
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
