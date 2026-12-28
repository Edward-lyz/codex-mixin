//! A device grant is separate from the portable provider configuration. A
//! backup or import must never resurrect an invitation or a revoked device.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{Datelike, TimeZone, Utc};
use ring::{digest, rand::SecureRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use super::storage::{LockPurpose, lock_stored_config, stored_config_path};
use crate::gateway_access::{
    AccessLimits, BudgetPeriod, BudgetSource, BudgetUnit, ProviderBudget, SCOPED_KEY_PREFIX,
};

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
    pub provider_id: Option<String>,
    pub source: BudgetSource,
    pub unit: BudgetUnit,
    pub total: u64,
    pub limit: u64,
    pub used: u64,
    pub reset_at: i64,
}

impl Meter {
    pub(crate) fn open(rule: &ProviderBudget, rows: &[Value], now: i64) -> anyhow::Result<Self> {
        ensure!(
            (1..=100).contains(&rule.percent),
            "budget percent must be between 1 and 100"
        );
        // Never infer a device's consumption from a change in an account-wide
        // percentage or currency balance. Only additive, metered units qualify.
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
            provider_id: rule.provider_id.clone(),
            source,
            unit,
            total,
            limit,
            used: 0,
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

pub(crate) fn issue(
    name: &str,
    limits: AccessLimits,
    meters: Vec<Meter>,
    direct: bool,
) -> anyhow::Result<Value> {
    let name = name.trim();
    ensure!(
        !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control),
        "device name must contain 1 to 128 printable bytes"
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
    let id = uuid::Uuid::new_v4().to_string();
    update(|grants, now| {
        let expires_at = now + INVITE_TTL.as_secs() as i64;
        let mut grant = Grant {
            id: id.clone(),
            name: name.to_owned(),
            issued_at: now,
            expires_at,
            paired_at: direct.then_some(now),
            digest: Vec::new(),
            scoped_digest: Vec::new(),
            masked_key: direct
                .then(|| format!("{SCOPED_KEY_PREFIX}...{}", &secret[secret.len() - 4..])),
            limits,
            meters,
        };
        grant.bind(&secret);
        grant.renew(now, &[])?;
        let mut result =
            json!({"id":id, "name":name, "limits":grant.limits, "meters":grant.meters});
        if direct {
            result["key"] = json!(secret);
            result["masked_key"] = json!(grant.masked_key);
            result["created_at"] =
                json!(Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        } else {
            result["ticket"] = json!(secret);
            result["expires_at"] = json!(expires_at);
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
        let key = if grant.limits.unrestricted() {
            crate::gateway_access::generate_gateway_api_key()?
        } else {
            scoped_key()?
        };
        grant.bind(&key);
        grant.paired_at = Some(now);
        Ok(Some((grant.id.clone(), key)))
    })
}

pub(crate) fn authenticate(key: &str) -> anyhow::Result<Option<Access>> {
    let hash = digest::digest(&digest::SHA256, key.as_bytes());
    load()?
        .into_iter()
        .find(|grant| grant.paired_at.is_some() && grant.matches(&hash))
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
) -> anyhow::Result<Option<Reservation>> {
    update(|grants, now| {
        let grant = grants
            .iter_mut()
            .find(|g| g.id == id && g.paired_at.is_some())
            .context("access revoked")?;
        grant.renew(now, &[])?;
        let mut output_limit = None;
        for meter in grant.meters.iter().filter(|m| m.matches(provider)) {
            if meter.reset_at <= now || meter.used >= meter.limit {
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
        let mut windows = Vec::new();
        let reserved = input.saturating_add(output_limit.unwrap_or_default());
        for meter in grant.meters.iter_mut().filter(|m| m.matches(provider)) {
            match meter.unit {
                BudgetUnit::Requests => meter.used += 1,
                BudgetUnit::Tokens => {
                    meter.used += reserved;
                    windows.push((meter.provider_id.clone(), meter.reset_at));
                }
            }
        }
        Ok(Some(Reservation {
            output_limit,
            debit: output_limit.map(|_| {
                Arc::new(TokenDebit {
                    id: id.to_owned(),
                    reserved,
                    windows,
                    settled: AtomicBool::new(false),
                })
            }),
        }))
    })
}

pub(crate) struct Reservation {
    pub output_limit: Option<u64>,
    pub debit: Option<Arc<TokenDebit>>,
}

/// Unmetered, interrupted or failed calls retain the pre-charge. A response
/// arriving after reset can only settle its own original windows.
#[derive(Debug)]
pub(crate) struct TokenDebit {
    id: String,
    reserved: u64,
    windows: Vec<(Option<String>, i64)>,
    settled: AtomicBool,
}

impl TokenDebit {
    pub(crate) fn settle(&self, actual: u64) {
        if self.settled.swap(true, Ordering::AcqRel) || actual == self.reserved {
            return;
        }
        // Commit before exposing completion. A detached write can race a
        // follow-up call or be dropped on shutdown. Use the same blocking
        // isolation as the live price loader in multithreaded gateways.
        let debit = self;
        let commit = || {
            if let Err(error) = update(|grants, _| {
                if let Some(grant) = grants.iter_mut().find(|g| g.id == debit.id) {
                    for meter in &mut grant.meters {
                        if debit
                            .windows
                            .iter()
                            .any(|(id, end)| *id == meter.provider_id && *end == meter.reset_at)
                        {
                            meter.used = meter
                                .used
                                .saturating_sub(debit.reserved)
                                .saturating_add(actual);
                        }
                    }
                }
                Ok(())
            }) {
                tracing::warn!(%error, "could not settle Mixin token reservation");
            }
        };
        if tokio::runtime::Handle::try_current().is_ok_and(|runtime| {
            runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        }) {
            tokio::task::block_in_place(commit);
        } else {
            commit();
        }
    }
}

pub fn list() -> anyhow::Result<Vec<serde_json::Value>> {
    let now = chrono::Utc::now().timestamp();
    load()?
        .into_iter()
        .filter(|g| g.masked_key.is_none() && (g.paired_at.is_some() || g.expires_at > now))
        .map(|mut g| {
            g.renew(now, &[])?;
            Ok(json!({
                "id": g.id, "name": g.name, "created_at": g.issued_at,
                "paired_at": g.paired_at, "expires_at": g.paired_at.is_none().then_some(g.expires_at),
                "status": if g.paired_at.is_some() { "paired" } else { "pending" },
                "limits": g.limits, "meters": g.meters,
            }))
        })
        .collect()
}

pub fn keys() -> anyhow::Result<Vec<Value>> {
    let now = Utc::now().timestamp();
    load()?
        .into_iter()
        .filter(|g| g.masked_key.is_some())
        .map(|mut g| {
            g.renew(now, &[])?;
            let created_at = chrono::DateTime::from_timestamp(g.issued_at, 0)
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            Ok(json!({
                "id": g.id, "name": g.name, "masked_key": g.masked_key,
                "created_at": created_at, "limits": g.limits, "meters": g.meters,
            }))
        })
        .collect()
}

pub fn revoke(id: &str) -> anyhow::Result<()> {
    remove(id, false)
}

pub fn revoke_key(id: &str) -> anyhow::Result<()> {
    remove(id, true)
}

fn remove(id: &str, direct: bool) -> anyhow::Result<()> {
    update(|grants, _| {
        let index = grants
            .iter()
            .position(|g| g.id == id && g.masked_key.is_some() == direct)
            .context("unknown or expired Mixin device")?;
        grants.remove(index);
        Ok(())
    })
}
