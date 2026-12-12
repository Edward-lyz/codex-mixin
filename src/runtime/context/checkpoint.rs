//! Authenticated local compaction checkpoints.
//!
//! A checkpoint replaces the history the client gave up. It is bound to one
//! context session and to the revision the engine had when the checkpoint was
//! issued. An eligible fork can inherit that checkpoint and replay it against
//! its own archive. A token from a newer engine state fails instead of silently
//! losing messages.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::GatewayError;

pub(crate) const CHECKPOINT_PREFIX: &str = "codex-mixin:context:v2:";
const MAX_PAYLOAD_BYTES: usize = 8 * 1024;
const VERSION: u8 = 2;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Checkpoint {
    version: u8,
    pub model: String,
    pub created_at: u64,
    pub session: String,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_len: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_tip: Option<String>,
}

/// Returns true when the item carries a local checkpoint token.
pub(crate) fn is_checkpoint_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("compaction")
        && item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|token| token.starts_with(CHECKPOINT_PREFIX))
}

/// Issues a checkpoint for the given session and revision.
pub(crate) fn encode(
    model: &str,
    session: &str,
    revision: i64,
    history_len: usize,
    history_tip: Option<String>,
    secret: &str,
) -> Result<String, GatewayError> {
    let payload = Checkpoint {
        version: VERSION,
        model: model.to_owned(),
        created_at: unix_seconds()?,
        session: session.to_owned(),
        revision,
        history_len: Some(history_len),
        history_tip,
    };
    seal(&payload, secret)
}

/// Opens a checkpoint token, rejecting tampering and other versions.
pub(crate) fn decode(token: &str, secret: &str) -> Result<Checkpoint, GatewayError> {
    let encoded = token
        .strip_prefix(CHECKPOINT_PREFIX)
        .ok_or_else(|| GatewayError::BadRequest("unsupported context checkpoint".to_owned()))?;
    let checkpoint = open(encoded, secret)?;
    if checkpoint.version != VERSION {
        return Err(GatewayError::BadRequest(
            "context checkpoint version mismatch".to_owned(),
        ));
    }
    if checkpoint.session.is_empty() {
        return Err(GatewayError::BadRequest(
            "context checkpoint has no session".to_owned(),
        ));
    }
    Ok(checkpoint)
}

fn seal(payload: &Checkpoint, secret: &str) -> Result<String, GatewayError> {
    // v2 stores nonce | ciphertext | tag. Serialize directly into the
    // ciphertext slot so sealing doesn't need a second payload buffer.
    let mut token = vec![0; NONCE_LEN];
    serde_json::to_writer(&mut token, payload)?;
    if token.len() - NONCE_LEN > MAX_PAYLOAD_BYTES {
        return Err(GatewayError::BadRequest(
            "context checkpoint exceeds 8 KiB".to_owned(),
        ));
    }
    let key = key_from_secret(secret)?;
    let mut nonce_bytes = [0_u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| GatewayError::Other(anyhow::anyhow!("generate context checkpoint nonce")))?;
    token[..NONCE_LEN].copy_from_slice(&nonce_bytes);
    let tag = key
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::empty(),
            &mut token[NONCE_LEN..],
        )
        .map_err(|_| GatewayError::Other(anyhow::anyhow!("encrypt context checkpoint")))?;
    token.extend_from_slice(tag.as_ref());
    let capacity = base64::encoded_len(token.len(), false).unwrap_or_default();
    let mut encoded = String::with_capacity(CHECKPOINT_PREFIX.len() + capacity);
    encoded.push_str(CHECKPOINT_PREFIX);
    URL_SAFE_NO_PAD.encode_string(token, &mut encoded);
    Ok(encoded)
}

fn open(encoded: &str, secret: &str) -> Result<Checkpoint, GatewayError> {
    // Bound the decoder allocation by the same payload limit as the issuer.
    let max_token = NONCE_LEN + MAX_PAYLOAD_BYTES + AES_256_GCM.tag_len();
    let max_encoded = base64::encoded_len(max_token, false)
        .ok_or_else(|| GatewayError::Other(anyhow::anyhow!("context checkpoint size overflow")))?;
    if encoded.len() > max_encoded {
        return Err(GatewayError::BadRequest(
            "invalid context checkpoint".to_owned(),
        ));
    }
    let mut token = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| GatewayError::BadRequest("invalid context checkpoint".to_owned()))?;
    let (nonce_bytes, sealed) = token
        .split_first_chunk_mut::<NONCE_LEN>()
        .ok_or_else(|| GatewayError::BadRequest("invalid context checkpoint".to_owned()))?;
    let key = key_from_secret(secret)?;
    let plaintext = key
        .open_in_place(
            Nonce::assume_unique_for_key(*nonce_bytes),
            Aad::empty(),
            sealed,
        )
        .map_err(|_| GatewayError::BadRequest("invalid context checkpoint".to_owned()))?;
    Ok(serde_json::from_slice(plaintext)?)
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
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| GatewayError::Other(error.into()))?
        .as_secs())
}
