//! A device grant is separate from the portable provider configuration. A
//! backup or import must never resurrect an invitation or a revoked device.
use std::time::Duration;

use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{digest, rand::SecureRandom};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use super::storage::{LockPurpose, lock_stored_config, stored_config_path};

// Long enough to move a link between personal computers, even over SSH.
const INVITE_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Serialize, Deserialize)]
struct Grant {
    id: String,
    name: String,
    issued_at: i64,
    expires_at: i64,
    paired_at: Option<i64>,
    digest: Vec<u8>,
}

impl Grant {
    fn matches(&self, hash: &digest::Digest) -> bool {
        bool::from(self.digest.as_slice().ct_eq(hash.as_ref()))
    }
}

fn load() -> anyhow::Result<Vec<Grant>> {
    let path = stored_config_path().with_added_extension("devices.json");
    match std::fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).context("read Mixin devices"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

fn update<T>(change: impl FnOnce(&mut Vec<Grant>, i64) -> anyhow::Result<T>) -> anyhow::Result<T> {
    // Share the config publication lock with relocation. Readers see the old
    // or new complete file. Only a single process can redeem each link.
    let path = stored_config_path();
    let _lock = lock_stored_config(&path, LockPurpose::Write)?;
    let mut grants = load()?;
    let now = chrono::Utc::now().timestamp();
    grants.retain(|grant| grant.paired_at.is_some() || grant.expires_at > now);
    let result = change(&mut grants, now)?;
    crate::platform::write_owner_only(
        &path.with_added_extension("devices.json"),
        &serde_json::to_vec(&grants)?,
    )?;
    Ok(result)
}

pub(crate) fn invite(name: &str) -> anyhow::Result<(String, String, i64)> {
    let name = name.trim();
    ensure!(
        !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control),
        "device name must contain 1 to 128 printable bytes"
    );
    let mut bytes = [0u8; crate::provider::remote::TICKET_BYTES];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("generate Mixin invitation"))?;
    let ticket = URL_SAFE_NO_PAD.encode(bytes);
    let id = uuid::Uuid::new_v4().to_string();
    update(|grants, now| {
        let expires_at = now + INVITE_TTL.as_secs() as i64;
        grants.push(Grant {
            id: id.clone(),
            name: name.to_owned(),
            issued_at: now,
            expires_at,
            paired_at: None,
            digest: digest::digest(&digest::SHA256, ticket.as_bytes())
                .as_ref()
                .to_vec(),
        });
        Ok((id, ticket, expires_at))
    })
}

pub(crate) fn pair(ticket: &str) -> anyhow::Result<Option<(String, String)>> {
    let hash = digest::digest(&digest::SHA256, ticket.as_bytes());
    // Invalid public traffic must not acquire the config lock or create files.
    if !load()?
        .iter()
        .any(|grant| grant.paired_at.is_none() && grant.matches(&hash))
    {
        return Ok(None);
    }
    update(|grants, now| {
        let Some(grant) = grants
            .iter_mut()
            .find(|grant| grant.paired_at.is_none() && grant.matches(&hash))
        else {
            return Ok(None);
        };
        let key = crate::gateway_access::generate_gateway_api_key()?;
        grant.digest = digest::digest(&digest::SHA256, key.as_bytes())
            .as_ref()
            .to_vec();
        grant.paired_at = Some(now);
        Ok(Some((grant.id.clone(), key)))
    })
}

pub(crate) fn authenticate(key: &str) -> anyhow::Result<Option<String>> {
    let hash = digest::digest(&digest::SHA256, key.as_bytes());
    Ok(load()?
        .into_iter()
        .find(|grant| grant.paired_at.is_some() && grant.matches(&hash))
        .map(|grant| grant.id))
}

pub fn list() -> anyhow::Result<Vec<serde_json::Value>> {
    let now = chrono::Utc::now().timestamp();
    Ok(load()?.into_iter().filter(|g| g.paired_at.is_some() || g.expires_at > now)
        .map(|g| serde_json::json!({
            "id": g.id, "name": g.name, "created_at": g.issued_at,
            "paired_at": g.paired_at, "expires_at": g.paired_at.is_none().then_some(g.expires_at),
            "status": if g.paired_at.is_some() { "paired" } else { "pending" },
        })).collect())
}

pub fn revoke(id: &str) -> anyhow::Result<()> {
    update(|grants, _| {
        let index = grants
            .iter()
            .position(|g| g.id == id)
            .context("unknown or expired Mixin device")?;
        grants.remove(index);
        Ok(())
    })
}
