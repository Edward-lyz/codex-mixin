//! A device grant is separate from the portable provider configuration. A
//! backup or import must never resurrect an invitation or a revoked device.
use std::io::{Read, Seek, Write};
use std::time::Duration;

use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{Datelike, TimeZone, Utc};
use ring::{digest, rand::SecureRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

use super::storage::{LockPurpose, lock_stored_config, stored_config_path};
use crate::gateway_access::{
    AccessLimits, BudgetPeriod, BudgetSource, BudgetUnit, ProviderBudget, SCOPED_KEY_PREFIX,
};

pub(crate) mod history;
pub(crate) mod sampled;

// Leave the same space for the displayed ordinal as for user-supplied names.
const MAX_NAME_BYTES: usize = 128;

/// Invitation limits apply only to new redemptions, never to device access.
#[derive(Clone, Copy)]
pub struct InvitationOptions {
    ttl: Duration,
    max_devices: u16,
}

impl InvitationOptions {
    // A shareable bearer should have a finite lifetime, even for a fleet.
    pub const MAX_MINUTES: u32 = 365 * 24 * 60;

    pub fn new(minutes: u32, max_devices: u16) -> anyhow::Result<Self> {
        ensure!(
            (1..=Self::MAX_MINUTES).contains(&minutes),
            "expires-in-minutes must be between 1 and {}",
            Self::MAX_MINUTES
        );
        ensure!(max_devices > 0, "max-devices must be positive");
        Ok(Self {
            ttl: Duration::from_mins(u64::from(minutes)),
            max_devices,
        })
    }
}

impl Default for InvitationOptions {
    fn default() -> Self {
        // Preserve the one-use, ten-minute window of pre-option clients.
        Self {
            ttl: Duration::from_mins(10),
            max_devices: 1,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Redemptions {
    max_devices: u16,
    paired_devices: u16,
}

#[derive(Clone, Serialize, Deserialize)]
struct Grant {
    // Extra listeners and relays must never accept credentials from another share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    share: Option<String>,
    id: String,
    name: String,
    issued_at: i64,
    expires_at: i64,
    paired_at: Option<i64>,
    // Missing in old files and on single-use links. Never copy a consumed
    // slot back from a revoked device or reconstruct counts from the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    redemptions: Option<Redemptions>,
    // Multi-use devices keep the issuer ID even after the invitation has
    // expired or filled. Single-use devices already reuse the invitation ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    invitation_id: Option<String>,
    digest: Vec<u8>,
    // Old gateways only compare digest and cannot enforce a policy. Leave
    // it empty for limited grants so a downgrade cannot widen their scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scoped_digest: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    masked_key: Option<String>,
    #[serde(default, skip_serializing_if = "AccessLimits::unrestricted")]
    limits: AccessLimits,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    meters: Vec<Meter>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<Pending>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    receipt: String,
    reserved: u64,
    windows: Vec<(usize, i64)>,
}

fn receipt_path(id: &str) -> anyhow::Result<std::path::PathBuf> {
    let id = uuid::Uuid::parse_str(id)?;
    Ok(stored_config_path().with_added_extension(format!("debit-{id}")))
}

// The complement detects a torn in-place write. A locked receipt belongs
// to an active stream. If the process exits without usage, retain its cap.
fn receipt_bytes(amount: u64) -> [u8; 16] {
    let mut record = [0; 16];
    record[..8].copy_from_slice(&amount.to_le_bytes());
    record[8..].copy_from_slice(&(!amount).to_le_bytes());
    record
}

/// A credential's public policy and debits. The secret and its digest never
/// become part of a request, a model listing, or a usage response.
#[derive(Debug, Clone)]
pub(crate) struct Access {
    pub id: String,
    pub limits: AccessLimits,
    pub meters: Vec<Meter>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Meter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sample: Option<sampled::Sample>,
    pub provider_id: Option<String>,
    pub source: BudgetSource,
    pub unit: BudgetUnit,
    pub total: u64,
    pub limit: u64,
    pub used: u64,
    pub reset_at: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncertain: bool,
}

impl Meter {
    pub(crate) fn open(rule: &ProviderBudget, rows: &[Value], now: i64) -> anyhow::Result<Self> {
        ensure!(
            (1..=100).contains(&rule.percent),
            "budget percent must be between 1 and 100"
        );
        if rule.source == BudgetSource::Sampled {
            return sampled::open(rule, rows, now);
        }
        ensure!(
            rule.quota_id.is_none() && rule.unit != BudgetUnit::Percent,
            "a percentage window requires a sampled budget"
        );
        // Automatic selection still requires additive vendor units. Sampling
        // must be requested explicitly and name a single account window.
        let official = rule.provider_id.as_deref().and_then(|id| {
            let mut windows = rows.iter().filter_map(|row| {
                if row["provider_id"] != id || !row["error"].is_null() {
                    return None;
                }
                let unit = match row["unit"].as_str()? {
                    "requests" => BudgetUnit::Requests,
                    "tokens" => BudgetUnit::Tokens,
                    _ => return None,
                };
                let total = row["limit"].as_u64().filter(|n| *n > 0)?;
                let reset = chrono::DateTime::parse_from_rfc3339(row["reset_at"].as_str()?)
                    .ok()?
                    .timestamp();
                (reset > now).then_some((unit, total, reset))
            });
            let first = windows.next()?;
            // Multiple overlapping vendor windows need an explicit custom
            // budget. Choosing the largest one would silently increase access.
            windows.next().is_none().then_some(first)
        });
        let (source, unit, total, reset_at) = match (rule.source, official) {
            (BudgetSource::Official | BudgetSource::Auto, Some((unit, total, reset))) => {
                (BudgetSource::Official, unit, total, reset)
            }
            (BudgetSource::Official, None) => anyhow::bail!(
                "no unambiguous requests/tokens quota window with a future reset; configure a custom budget"
            ),
            _ => {
                let total = rule.total.filter(|n| *n > 0).context(
                    "a positive custom total is required when the provider has no measurable quota",
                )?;
                let date = Utc
                    .timestamp_opt(now, 0)
                    .single()
                    .context("invalid budget clock")?
                    .date_naive();
                let next = match rule.period {
                    BudgetPeriod::Day => date.succ_opt(),
                    BudgetPeriod::Month => date
                        .with_day(1)
                        .and_then(|first| first.checked_add_months(chrono::Months::new(1))),
                }
                .and_then(|day| day.and_hms_opt(0, 0, 0))
                .context("budget reset outside the calendar")?;
                (
                    BudgetSource::Custom,
                    rule.unit,
                    total,
                    next.and_utc().timestamp(),
                )
            }
        };
        // Allocate only whole requests or tokens. Use a wider intermediate
        // so a high token allowance cannot overflow before division.
        let limit = (u128::from(total) * u128::from(rule.percent) / 100) as u64;
        ensure!(
            limit > 0,
            "the selected share is less than one request or token"
        );
        Ok(Self {
            sample: None,
            provider_id: rule.provider_id.clone(),
            source,
            unit,
            total,
            limit,
            used: 0,
            uncertain: false,
            reset_at,
        })
    }

    pub(crate) fn matches(&self, provider: &str) -> bool {
        self.provider_id.as_deref().is_none_or(|id| id == provider)
    }
}

impl Grant {
    fn matches(&self, hash: &digest::Digest) -> bool {
        let expected = if self.limits.unrestricted() {
            &self.digest
        } else {
            &self.scoped_digest
        };
        bool::from(expected.as_slice().ct_eq(hash.as_ref()))
    }

    fn bind(&mut self, secret: &str) {
        let target = if self.limits.unrestricted() {
            &mut self.digest
        } else {
            &mut self.scoped_digest
        };
        *target = digest::digest(&digest::SHA256, secret.as_bytes())
            .as_ref()
            .to_vec();
    }

    fn renew(&mut self, now: i64, rows: &[Value]) -> anyhow::Result<()> {
        ensure!(
            self.meters.len() == self.limits.budgets.len(),
            "incomplete access budget"
        );
        for (rule, meter) in self.limits.budgets.iter().zip(&mut self.meters) {
            ensure!(
                rule.provider_id == meter.provider_id,
                "inconsistent access budget"
            );
            if rule.source == BudgetSource::Sampled {
                ensure!(
                    meter.sample.is_some()
                        && meter.unit == BudgetUnit::Percent
                        && meter.source == BudgetSource::Sampled,
                    "incomplete sampled budget"
                );
                continue;
            }
            if meter.reset_at <= now {
                // Resolve auto at issuance. A transient vendor outage cannot
                // grant a second allowance or switch units in an active share.
                let mut locked = rule.clone();
                locked.source = meter.source;
                if locked.source == BudgetSource::Official {
                    // If this one vendor is offline or changed units, leave
                    // only that allowance expired. Other providers still work.
                    if let Ok(next) = Meter::open(&locked, rows, now)
                        && next.unit == meter.unit
                    {
                        *meter = next;
                    }
                } else {
                    *meter = Meter::open(&locked, rows, now)?;
                }
            }
        }
        Ok(())
    }

    fn access(&self) -> Access {
        Access {
            id: self.id.clone(),
            limits: self.limits.clone(),
            meters: self.meters.clone(),
        }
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

// Readers share the lock so a read-only probe cannot make a completed
// receipt look like an in-flight writer to the admission transaction.
fn unlocked_receipt(path: &std::path::Path) -> std::io::Result<Option<std::fs::File>> {
    let file = std::fs::File::open(path)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn read_receipt(mut file: std::fs::File) -> anyhow::Result<u64> {
    let mut bytes = [0; 16];
    file.read_exact(&mut bytes)?;
    let actual = u64::from_le_bytes(bytes[..8].try_into()?);
    ensure!(bytes == receipt_bytes(actual), "incomplete token receipt");
    Ok(actual)
}

// A fresh process may be the first reader after a publication failure.
// Keep ordinary authentication read-only when there is nothing to recover.
fn current_grants() -> anyhow::Result<Vec<Grant>> {
    let grants = load()?;
    for pending in grants.iter().flat_map(|g| &g.pending) {
        if !matches!(unlocked_receipt(&receipt_path(&pending.receipt)?), Ok(None)) {
            update(|_, _| Ok(()))?;
            return load();
        }
    }
    Ok(grants)
}

fn update<T>(change: impl FnOnce(&mut Vec<Grant>, i64) -> anyhow::Result<T>) -> anyhow::Result<T> {
    // Share the config publication lock with relocation. Readers see the old
    // or new complete file. Slot consumption and device issuance commit together.
    let path = stored_config_path();
    let _lock = lock_stored_config(&path, LockPurpose::Write)?;
    let mut grants = load()?;
    let mut completed = Vec::new();
    for grant in &mut grants {
        for pending in std::mem::take(&mut grant.pending) {
            let receipt = receipt_path(&pending.receipt)?;
            let actual = match unlocked_receipt(&receipt) {
                Ok(None) => {
                    grant.pending.push(pending);
                    continue;
                }
                Ok(Some(file)) => read_receipt(file),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(error.into()),
                Err(error) => return Err(error.into()),
            };
            if let Err(error) = &actual {
                tracing::error!(%error, "unreadable token receipt; blocking affected windows");
            }
            for (index, end) in pending.windows {
                if let Some(meter) = grant.meters.get_mut(index)
                    && meter.unit == BudgetUnit::Tokens
                    && meter.reset_at == end
                {
                    let Ok(actual) = actual else {
                        meter.uncertain = true;
                        continue;
                    };
                    meter.used = meter
                        .used
                        .saturating_sub(pending.reserved)
                        .saturating_add(actual);
                }
            }
            completed.push(receipt);
        }
    }
    let now = chrono::Utc::now().timestamp();
    grants.retain(|grant| grant.paired_at.is_some() || grant.expires_at > now);
    let result = change(&mut grants, now)?;
    crate::platform::write_owner_only(
        &path.with_added_extension("devices.json"),
        &serde_json::to_vec(&grants)?,
    )?;
    if !completed.is_empty() || grants.iter().any(|grant| !grant.pending.is_empty()) {
        crate::platform::sync_published_file(&path.with_added_extension("devices.json"), None)?;
    }
    // The meter change and removal of its pending ID publish atomically.
    for receipt in completed {
        if let Err(error) = std::fs::remove_file(receipt) {
            tracing::warn!(%error, "remove committed token receipt");
        }
    }
    Ok(result)
}

pub(crate) fn issue(
    name: &str,
    limits: AccessLimits,
    mut meters: Vec<Meter>,
    invitation: Option<InvitationOptions>,
    share: Option<String>,
) -> anyhow::Result<Value> {
    let direct = invitation.is_none();
    let options = invitation.unwrap_or_default();
    let name = name.trim();
    ensure!(
        !name.is_empty() && name.len() <= MAX_NAME_BYTES && !name.chars().any(char::is_control),
        "device name must contain 1 to {MAX_NAME_BYTES} printable bytes"
    );
    let secret = if direct {
        ensure!(
            !limits.unrestricted(),
            "a scoped access key requires at least one limit"
        );
        scoped_key()?
    } else {
        let mut bytes = [0u8; crate::provider::remote::TICKET_BYTES];
        ring::rand::SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("generate Mixin invitation"))?;
        URL_SAFE_NO_PAD.encode(bytes)
    };
    sampled::capture_cursor(&mut meters)?;
    let id = uuid::Uuid::new_v4().to_string();
    update(|grants, now| {
        sampled::align(&mut meters, grants);
        let expires_at = now + options.ttl.as_secs() as i64;
        let mut grant = Grant {
            share,
            id: id.clone(),
            name: name.to_owned(),
            issued_at: now,
            expires_at,
            paired_at: direct.then_some(now),
            redemptions: (options.max_devices > 1).then_some(Redemptions {
                max_devices: options.max_devices,
                paired_devices: 0,
            }),
            invitation_id: None,
            digest: Vec::new(),
            scoped_digest: Vec::new(),
            masked_key: direct
                .then(|| format!("{SCOPED_KEY_PREFIX}...{}", &secret[secret.len() - 4..])),
            limits,
            meters,
            pending: Vec::new(),
        };
        grant.bind(&secret);
        grant.renew(now, &[])?;
        let mut result = json!({"id":id, "name":name, "limits":grant.limits, "meters":sampled::views(&grant.meters, now)});
        if direct {
            result["key"] = json!(secret);
            result["masked_key"] = json!(grant.masked_key);
            result["created_at"] =
                json!(Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        } else {
            result["ticket"] = json!(secret);
            result["expires_at"] = json!(expires_at);
            result["max_devices"] = json!(options.max_devices);
            result["paired_devices"] = json!(0);
            result["remaining_devices"] = json!(options.max_devices);
        }
        grants.push(grant);
        Ok(result)
    })
}

fn scoped_key() -> anyhow::Result<String> {
    let key = crate::gateway_access::generate_gateway_api_key()?;
    Ok(format!(
        "{SCOPED_KEY_PREFIX}{}",
        key.trim_start_matches("sk-")
    ))
}

pub(crate) fn pair(ticket: &str, share: Option<&str>) -> anyhow::Result<Option<(String, String)>> {
    let hash = digest::digest(&digest::SHA256, ticket.as_bytes());
    // Invalid public traffic must not acquire the config lock or create files.
    if !load()?.iter().any(|grant| {
        grant.share.as_deref() == share && grant.paired_at.is_none() && grant.matches(&hash)
    }) {
        return Ok(None);
    }
    update(|grants, now| {
        let Some(index) = grants.iter().position(|grant| {
            grant.share.as_deref() == share && grant.paired_at.is_none() && grant.matches(&hash)
        }) else {
            return Ok(None);
        };
        // update() drops expired invitations under the publication lock.
        // Keep the template unspent. Each redemption has its own counters,
        // concurrent permits, history database and revocable credential.
        let mut grant = grants.remove(index);
        if let Some(slots) = &mut grant.redemptions {
            ensure!(
                slots.paired_devices < slots.max_devices,
                "invalid invitation count"
            );
            slots.paired_devices += 1;
            let ordinal = slots.paired_devices;
            if ordinal < slots.max_devices {
                grants.insert(index, grant.clone());
            }
            grant.redemptions = None;
            grant.invitation_id = Some(std::mem::replace(
                &mut grant.id,
                uuid::Uuid::new_v4().to_string(),
            ));
            let suffix = format!(" #{ordinal}");
            grant.name.truncate(
                grant
                    .name
                    .floor_char_boundary(MAX_NAME_BYTES - suffix.len()),
            );
            grant.name.push_str(&suffix);
        }
        // Join the current comparison interval without inheriting peer spend.
        sampled::align(&mut grant.meters, grants);
        let key = if grant.limits.unrestricted() {
            crate::gateway_access::generate_gateway_api_key()?
        } else {
            scoped_key()?
        };
        grant.bind(&key);
        grant.paired_at = Some(now);
        let id = grant.id.clone();
        grants.push(grant);
        Ok(Some((id, key)))
    })
}

pub(crate) fn authenticate(key: &str, share: Option<&str>) -> anyhow::Result<Option<Access>> {
    let hash = digest::digest(&digest::SHA256, key.as_bytes());
    current_grants()?
        .into_iter()
        .find(|grant| {
            grant.share.as_deref() == share && grant.paired_at.is_some() && grant.matches(&hash)
        })
        .map(|mut grant| {
            grant.renew(Utc::now().timestamp(), &[])?;
            Ok(grant.access())
        })
        .transpose()
}

pub(crate) fn refresh_official(id: &str, rows: &[Value]) -> anyhow::Result<Access> {
    update(|grants, now| {
        let grant = grants
            .iter_mut()
            .find(|g| g.id == id && g.paired_at.is_some())
            .context("access revoked")?;
        grant.renew(now, rows)?;
        Ok(grant.access())
    })
}

/// Reserve every applicable share in the same transaction. Concurrent
/// requests cannot both take the last request or spend the same tokens.
pub(crate) fn reserve(
    id: &str,
    provider: &str,
    input: u64,
    requested_output: u64,
    preview: bool,
) -> anyhow::Result<Option<Reservation>> {
    reserve_inner(id, provider, input, requested_output, preview, None, None)
}

/// Refusal of a non-preview reserve by caller cancellation or send deadline
/// (as opposed to `Ok(None)`, which always means insufficient device budget).
#[derive(Debug)]
pub(crate) struct ChargeGuardRefused;

impl std::fmt::Display for ChargeGuardRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("charge admission refused by cancellation or deadline guard")
    }
}

impl std::error::Error for ChargeGuardRefused {}
pub(crate) fn reserve_cancellable(
    id: &str,
    provider: &str,
    input: u64,
    requested_output: u64,
    cancelled: &CancellationToken,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<Option<Reservation>> {
    reserve_inner(
        id,
        provider,
        input,
        requested_output,
        false,
        Some(cancelled),
        deadline,
    )
}

fn reserve_inner(
    id: &str,
    provider: &str,
    input: u64,
    requested_output: u64,
    preview: bool,
    cancelled: Option<&CancellationToken>,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<Option<Reservation>> {
    update(|grants, now| {
        // Recheck after acquiring the publication lock. The caller or
        // recipient may have disappeared while this thread was waiting.
        if cancelled.is_some_and(CancellationToken::is_cancelled)
            || deadline.is_some_and(|d| std::time::Instant::now() >= d)
        {
            return Err(ChargeGuardRefused.into());
        }
        let grant = grants
            .iter_mut()
            .find(|g| g.id == id && g.paired_at.is_some())
            .context("access revoked")?;
        grant.renew(now, &[])?;
        let mut output_limit = None;
        for meter in grant.meters.iter().filter(|m| m.matches(provider)) {
            if meter.uncertain
                || meter.reset_at <= now
                || meter.used >= meter.limit
                || meter.sample.as_ref().is_some_and(|s| s.blocked(now))
            {
                return Ok(None);
            }
            if meter.unit == BudgetUnit::Tokens {
                let remaining = (meter.limit - meter.used).saturating_sub(input);
                if remaining == 0 {
                    return Ok(None);
                }
                let output = output_limit.unwrap_or(requested_output).min(remaining);
                if output == 0 {
                    return Ok(None);
                }
                output_limit = Some(output);
            }
        }
        if preview {
            return Ok(Some(Reservation {
                output_limit,
                debit: None,
            }));
        }
        // The payload is already serialized. A concurrent call may have
        // consumed the remaining allowance since conversion.
        if output_limit.is_some_and(|cap| cap < requested_output) {
            return Ok(None);
        }
        let mut windows = Vec::new();
        let reserved = input.saturating_add(output_limit.unwrap_or_default());
        for (index, meter) in grant
            .meters
            .iter_mut()
            .enumerate()
            .filter(|(_, m)| m.matches(provider))
        {
            match meter.unit {
                BudgetUnit::Requests => meter.used += 1,
                BudgetUnit::Percent => {
                    let sample = meter.sample.as_mut().context("missing quota sample")?;
                    sample.activity_at = now;
                }
                BudgetUnit::Tokens => {
                    meter.used += reserved;
                    windows.push((index, meter.reset_at));
                }
            }
        }
        let debit = if output_limit.is_some() {
            let receipt = uuid::Uuid::new_v4().to_string();
            let path = receipt_path(&receipt)?;
            // Allocate the full record before accepting the call, so a
            // failed rename of devices.json cannot discard an overage.
            // Zeroes are intentionally not a valid amount/complement pair.
            // A hard crash mid-write must not make an overage look settled.
            crate::platform::write_owner_only(&path, &[0; 16])?;
            let file = std::fs::File::options()
                .read(true)
                .write(true)
                .open(&path)?;
            crate::platform::sync_published_file(&path, Some(&file))?;
            file.lock()?;
            grant.pending.push(Pending {
                receipt,
                reserved,
                windows,
            });
            Some(Receipt {
                file,
                amount: Some(reserved),
            })
        } else {
            None
        };
        Ok(Some(Reservation {
            output_limit,
            debit,
        }))
    })
}

pub(crate) struct Reservation {
    pub output_limit: Option<u64>,
    pub debit: Option<Receipt>,
}

#[derive(Debug)]
pub(crate) struct Receipt {
    file: std::fs::File,
    amount: Option<u64>,
}

impl Receipt {
    fn persist(&mut self) -> std::io::Result<()> {
        if let Some(amount) = self.amount {
            self.file.rewind()?;
            self.file.write_all(&receipt_bytes(amount))?;
            self.file.sync_all()?;
            self.amount = None;
        }
        Ok(())
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        // Failed/retried streams retain the original reservation. If writing
        // actual usage failed, retry that amount, never the old estimate.
        if let Err(error) = self.persist() {
            tracing::error!(%error, "cannot persist final token receipt");
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct TokenDebit(pub std::sync::Mutex<Option<Receipt>>);

impl TokenDebit {
    pub(crate) fn settle(&self, actual: u64) {
        let commit = || -> anyhow::Result<()> {
            let mut slot = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(receipt) = slot.as_mut() {
                receipt.amount = Some(actual);
                receipt.persist()?;
                // Unlock only after the actual amount is durable. Any later
                // ledger transaction can finish this settlement exactly once.
                slot.take();
                update(|_, _| Ok(()))?;
            }
            Ok(())
        };
        let result = if tokio::runtime::Handle::try_current().is_ok_and(|runtime| {
            runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        }) {
            tokio::task::block_in_place(commit)
        } else {
            commit()
        };
        if let Err(error) = result {
            tracing::warn!(%error, "pending Mixin token settlement");
        }
    }
}

pub fn list() -> anyhow::Result<(Vec<Value>, Vec<String>)> {
    let now = chrono::Utc::now().timestamp();
    let devices = current_grants()?
        .into_iter()
        .filter(|g| g.masked_key.is_none() && (g.paired_at.is_some() || g.expires_at > now))
        .map(|mut g| {
            g.renew(now, &[])?;
            let mut device = json!({
                "id": g.id, "name": g.name, "created_at": g.issued_at,
                "paired_at": g.paired_at, "expires_at": g.paired_at.is_none().then_some(g.expires_at),
                "status": if g.paired_at.is_some() { "paired" } else { "pending" },
                "limits": g.limits, "meters": sampled::views(&g.meters,now),
            });
            if g.paired_at.is_none() {
                let (max, used) = g.redemptions.map_or((1, 0), |slots| (slots.max_devices, slots.paired_devices));
                device["max_devices"] = json!(max);
                device["paired_devices"] = json!(used);
                device["remaining_devices"] = json!(max.checked_sub(used).context("invalid invitation count")?);
            } else if let Some(invitation_id) = g.invitation_id {
                device["invitation_id"] = json!(invitation_id);
            }
            Ok(device)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    // Discovery is optional. Never block device revocation on a missing interface.
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    let mut urls = Vec::new();
    let directory = stored_config_path().with_added_extension("listeners");
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(mut file) = std::fs::File::options()
            .read(true)
            .write(true)
            .open(entry.path())
        else {
            continue;
        };
        if !matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
            continue;
        }
        let mut value = String::new();
        if file.read_to_string(&mut value).is_err() {
            continue;
        }
        let Ok(bind) = value.parse::<std::net::SocketAddr>() else {
            continue;
        };
        for interface in &interfaces {
            let ip = interface.ip();
            if !interface.is_oper_up()
                || ip.is_ipv4() != bind.is_ipv4()
                || (!bind.ip().is_unspecified() && bind.ip() != ip)
                || (bind.ip().is_unspecified() && ip.is_loopback())
            {
                continue;
            }
            let url = format!("http://{}", std::net::SocketAddr::new(ip, bind.port()));
            if crate::provider::remote::public_root(&url).is_ok() {
                urls.push(url);
            }
        }
    }
    urls.sort_unstable();
    urls.dedup();
    Ok((devices, urls))
}

pub fn keys() -> anyhow::Result<Vec<Value>> {
    let now = Utc::now().timestamp();
    current_grants()?
        .into_iter()
        .filter(|g| g.masked_key.is_some())
        .map(|mut g| {
            g.renew(now, &[])?;
            let created_at = chrono::DateTime::from_timestamp(g.issued_at, 0)
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            Ok(json!({
                "id": g.id, "name": g.name, "masked_key": g.masked_key,
                "created_at": created_at, "limits": g.limits, "meters": sampled::views(&g.meters,now),
            }))
        })
        .collect()
}

pub fn revoke(id: &str) -> anyhow::Result<()> {
    // Match the live ledger under the same lock as pair(). The last slot
    // may have been taken since the user opened the confirmation dialog.
    remove(
        |g| g.masked_key.is_none() && (g.id == id || g.invitation_id.as_deref() == Some(id)),
        false,
    )
}

pub(crate) fn revoke_share(share: &str) -> anyhow::Result<()> {
    remove(|g| g.share.as_deref() == Some(share), true)
}

pub fn revoke_key(id: &str) -> anyhow::Result<()> {
    remove(|g| g.masked_key.is_some() && g.id == id, false)
}

fn remove(matches: impl Fn(&Grant) -> bool, allow_empty: bool) -> anyhow::Result<()> {
    let removed = update(|grants, _| {
        let removed: Vec<_> = grants.extract_if(.., |g| matches(g)).collect();
        ensure!(
            allow_empty || !removed.is_empty(),
            "unknown or expired Mixin device"
        );
        Ok(removed)
    })?;
    // Publish all removals before retiring receipts and history. A streaming
    // writer may still hold an open handle, but cannot charge a revoked grant.
    for grant in &removed {
        for pending in &grant.pending {
            if let Err(error) = std::fs::remove_file(receipt_path(&pending.receipt)?) {
                tracing::warn!(%error,"remove revoked token receipt");
            }
        }
    }
    history::remove_revoked(removed.iter().map(|grant| grant.id.as_str()))
}
