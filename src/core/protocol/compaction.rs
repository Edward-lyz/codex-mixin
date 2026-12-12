use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::error::GatewayError;

pub(crate) const TOKEN_PREFIX: &str = "codex-mixin:compaction:v1:";
pub(crate) const MAX_SUMMARY_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompactionSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_transcript: Option<String>,
    pub goal: String,
    pub constraints: Vec<String>,
    pub decisions: Vec<String>,
    pub files: Vec<String>,
    pub tool_results: Vec<String>,
    pub pending_work: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CompactionPayload {
    version: u8,
    // Retained for token-format compatibility; checkpoints are model-portable.
    #[serde(rename = "model")]
    _model: String,
    created_at: u64,
    summary: CompactionSummary,
}

/// Lazily supplies the compaction secret, so requests without compaction
/// items never touch stored configuration.
pub(crate) type SecretSource<'a> = &'a dyn Fn() -> Result<String, GatewayError>;

pub(crate) fn encode(
    model: &str,
    summary: CompactionSummary,
    secret: &str,
) -> Result<String, GatewayError> {
    let payload = CompactionPayload {
        version: 1,
        _model: model.to_owned(),
        created_at: unix_seconds()?,
        summary,
    };
    // v1 stores a 12-byte AES-GCM nonce | ciphertext | tag. Serialize after the
    // nonce so sealing and base64 encoding share the same buffer.
    let mut token = vec![0; NONCE_LEN];
    serde_json::to_writer(&mut token, &payload)?;
    if token.len() - NONCE_LEN > MAX_SUMMARY_BYTES {
        return Err(GatewayError::BadRequest(
            "compaction summary exceeds 64 KiB".to_owned(),
        ));
    }
    let key = key_from_secret(secret)?;
    let mut nonce_bytes = [0_u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| GatewayError::Other(anyhow::anyhow!("generate compaction nonce")))?;
    token[..NONCE_LEN].copy_from_slice(&nonce_bytes);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let tag = key
        .seal_in_place_separate_tag(nonce, Aad::empty(), &mut token[NONCE_LEN..])
        .map_err(|_| GatewayError::Other(anyhow::anyhow!("encrypt compaction summary")))?;
    token.extend_from_slice(tag.as_ref());
    // The payload is bounded by MAX_SUMMARY_BYTES, well below base64's overflow limit.
    let capacity = base64::encoded_len(token.len(), false).unwrap_or_default();
    let mut encoded = String::with_capacity(TOKEN_PREFIX.len() + capacity);
    encoded.push_str(TOKEN_PREFIX);
    URL_SAFE_NO_PAD.encode_string(token, &mut encoded);
    Ok(encoded)
}

pub(crate) fn is_local_token(token: &str) -> bool {
    token.starts_with(TOKEN_PREFIX)
}

pub(crate) fn decode(token: &str, secret: &str) -> Result<CompactionSummary, GatewayError> {
    let encoded = token
        .strip_prefix(TOKEN_PREFIX)
        .ok_or_else(|| GatewayError::BadRequest("unsupported compaction token".to_owned()))?;
    let mut token = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| GatewayError::BadRequest("invalid compaction token".to_owned()))?;
    let (nonce_bytes, sealed) = token
        .split_first_chunk_mut::<NONCE_LEN>()
        .ok_or_else(|| GatewayError::BadRequest("invalid compaction token".to_owned()))?;
    let key = key_from_secret(secret)?;
    let plaintext = key
        .open_in_place(
            Nonce::assume_unique_for_key(*nonce_bytes),
            Aad::empty(),
            sealed,
        )
        .map_err(|_| GatewayError::BadRequest("invalid compaction token".to_owned()))?;
    let payload: CompactionPayload = serde_json::from_slice(plaintext)?;
    if payload.version != 1 {
        return Err(GatewayError::BadRequest(
            "compaction token version mismatch".to_owned(),
        ));
    }
    // Validate even older checkpoints that no longer fit the transcript.
    // Reuse the authenticated buffer for the canonical summary size check.
    token.clear();
    serde_json::to_writer(&mut token, &payload.summary)?;
    if token.len() > MAX_SUMMARY_BYTES {
        return Err(GatewayError::BadRequest(
            "compaction summary exceeds 64 KiB".to_owned(),
        ));
    }
    Ok(payload.summary)
}

pub(crate) fn summary_text(summary: &CompactionSummary) -> String {
    if let Some(transcript) = summary.local_transcript.as_deref() {
        return format!(
            "[Locally compacted conversation; tool arguments, tool outputs, reasoning, and media were omitted]\n{transcript}\n[End locally compacted conversation]"
        );
    }
    // Old tokens retain their schema, but tool results must stay omitted even
    // when a structured summary is compacted again into a local transcript.
    format!(
        "[Conversation summary from codex-mixin compaction; tool results omitted]\nGoal: {}\nConstraints: {}\nDecisions: {}\nFiles: {}\nPending work: {}\n[End conversation summary]",
        summary.goal,
        summary.constraints.join("\n- "),
        summary.decisions.join("\n- "),
        summary.files.join("\n- "),
        summary.pending_work.join("\n- "),
    )
}

fn key_from_secret(secret: &str) -> Result<LessSafeKey, GatewayError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(secret)
        .map_err(|_| GatewayError::Other(anyhow::anyhow!("invalid compaction secret")))?;
    let key = UnboundKey::new(&AES_256_GCM, &bytes)
        .map_err(|_| GatewayError::Other(anyhow::anyhow!("invalid compaction secret")))?;
    Ok(LessSafeKey::new(key))
}

fn unix_seconds() -> Result<u64, GatewayError> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| GatewayError::Other(error.into()))?
        .as_secs())
}
