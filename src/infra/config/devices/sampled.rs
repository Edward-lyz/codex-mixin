//! Apportion the *change* of a named upstream window across completed turns.
//! Only the owner sees the reconciliation details. Recipients see their meter.
use super::{BudgetSource, BudgetUnit, Meter, ProviderBudget, load, stored_config_path};
use crate::usage::{self, PricedTurn};
use anyhow::{Context, ensure};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    time::Duration,
};

pub(crate) const INTERVAL: Duration = Duration::from_secs(10);
// Allow two missed reads before pausing the affected grants. Stop background
// vendor traffic after two idle minutes and refresh before the next debit.
const STALE_SECS: i64 = 30;
const IDLE_SECS: i64 = 120;
const SCALE: u64 = 1_000_000; // millionths of a percentage point
const FULL: u64 = 100 * SCALE;
const RECEIPTS: usize = 12; // bounded owner-only drill-down, newest window
const UNSTARTED: i64 = i64::MAX;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Sample {
    quota_id: String,
    label: String,
    prefixes: Option<Vec<String>>,
    observed: u64,
    #[serde(default)]
    observed_raw: Option<f64>,
    #[serde(default)]
    observed_limit: Option<f64>,
    checked_at: i64,
    #[serde(default)]
    attempted_at: i64,
    through: i64,
    #[serde(default)]
    window_start_ms: i64,
    pub(super) activity_at: i64,
    unassigned: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<Value>,
}

fn points(value: u64) -> f64 {
    value as f64 / SCALE as f64
}

impl Meter {
    pub(crate) fn amount(&self, amount: u64) -> Value {
        if self.sample.is_some() {
            json!(points(amount))
        } else {
            json!(amount)
        }
    }
}

pub(super) fn views(meters: &[Meter], now: i64) -> Vec<Value> {
    meters.iter().map(|meter|{
        let Some(s)=&meter.sample else{return json!(meter)};
        let status=if meter.used>=meter.limit {"exhausted"}
            else if let Some(issue)=&s.issue {issue.as_str()}
            else if meter.reset_at<=now {"reset_pending"}
            else if s.observed>=FULL {"upstream_exhausted"}
            else if s.idle(now) {"idle"}
            else if s.unavailable(now) {"stale"}
            else {"active"};
        json!({
            "source":meter.source,"unit":"percent","provider_id":meter.provider_id,
            "quota_id":s.quota_id,"label":s.label,"total":100,"limit":points(meter.limit),
            "used":points(meter.used),"remaining":points(meter.limit.saturating_sub(meter.used)),
            "reset_at":(meter.reset_at!=UNSTARTED).then_some(meter.reset_at),"estimated":true,
            "sampled_at":s.checked_at,"sample_status":status,"last_allocation":s.last,
            "unattributed":points(s.unassigned),"sample_interval_seconds":INTERVAL.as_secs()
        })
    }).collect()
}

impl Sample {
    pub(crate) fn includes(&self, model: &str) -> bool {
        self.prefixes
            .as_ref()
            .is_none_or(|list| list.iter().any(|prefix| model.starts_with(prefix)))
    }
    fn idle(&self, now: i64) -> bool {
        now.saturating_sub(self.activity_at) >= IDLE_SECS
    }
    pub(crate) fn unavailable(&self, now: i64) -> bool {
        self.issue.is_some()
            || now < self.checked_at
            || now.saturating_sub(self.checked_at) >= STALE_SECS
    }
    pub(super) fn blocked(&self, now: i64) -> bool {
        self.observed >= FULL || self.unavailable(now)
    }
}

struct Reading<'a> {
    row: &'a Value,
    used: f64,
    limit: f64,
    reset: i64,
}

impl Reading<'_> {
    /// The reading in millionths of a percentage point. Keeping the raw
    /// amount and limit lets a quota adjustment rebase without charging it.
    fn normalized(&self) -> u64 {
        ((self.used / self.limit) * FULL as f64)
            .round()
            .clamp(0.0, FULL as f64) as u64
    }
}
fn reading<'a>(
    rows: &'a [Value],
    provider: &str,
    id: &str,
    now: i64,
) -> anyhow::Result<Reading<'a>> {
    let mut matches = rows
        .iter()
        .filter(|r| r["provider_id"] == provider && r["quota_id"] == id);
    let row = matches.next().context("quota window missing")?;
    ensure!(
        matches.next().is_none() && row["error"].is_null(),
        "expected a single readable quota window"
    );
    let limit = row["limit"]
        .as_f64()
        .filter(|n| n.is_finite() && *n > 0.0)
        .context("invalid quota limit")?;
    let used = row["used"]
        .as_f64()
        .filter(|n| n.is_finite() && (0.0..=limit).contains(n))
        .context("invalid quota measurement")?;
    let reset = if !row["reset_at"].is_null() {
        chrono::DateTime::parse_from_rfc3339(
            row["reset_at"]
                .as_str()
                .context("quota reset is not available")?,
        )?
        .timestamp()
    } else if row["window_seconds"].as_u64().is_some_and(|n| n > 0) {
        ensure!(used == 0.0, "quota reset is not available");
        // Some vendors only start the window on the first billable call.
        UNSTARTED
    } else if lifetime_total(row) {
        // Only explicitly non-renewing totals may skip a measured reset.
        UNSTARTED
    } else {
        anyhow::bail!("quota reset is not available");
    };
    ensure!(reset > now, "quota window has expired");
    Ok(Reading {
        row,
        used,
        limit,
        reset,
    })
}

/// A wallet balance or a purchased credit total never renews. A periodic
/// plan or an unlabelled quota without reset information cannot be sampled.
fn lifetime_total(row: &Value) -> bool {
    row["kind"] == "balance"
        || (row["kind"].is_null()
            && (row["credits"] == true || row["unit"].as_str() == Some("credits")))
}

pub(super) fn open(rule: &ProviderBudget, rows: &[Value], now: i64) -> anyhow::Result<Meter> {
    let provider = rule
        .provider_id
        .as_deref()
        .context("sampled budgets require one provider")?;
    let id = rule
        .quota_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .context("choose a quota window")?;
    ensure!(
        rule.total.is_none() && rule.unit != BudgetUnit::Tokens,
        "sampled budgets use a percentage, not a token total"
    );
    let Reading {
        row,
        used,
        limit,
        reset,
    } = reading(rows, provider, id, now)?;
    let prefixes = if row["source"] == "agy_oauth" {
        let prefixes = crate::provider::agy::quota_prefixes(id);
        ensure!(
            !prefixes.is_empty(),
            "unrecognized AGY model family for quota window"
        );
        Some(prefixes.iter().map(|prefix| (*prefix).to_owned()).collect())
    } else {
        None
    };
    Ok(Meter {
        provider_id: rule.provider_id.clone(),
        source: BudgetSource::Sampled,
        unit: BudgetUnit::Percent,
        total: FULL,
        limit: u64::from(rule.percent) * SCALE,
        used: 0,
        reset_at: reset,
        uncertain: false,
        sample: Some(Sample {
            quota_id: id.into(),
            label: row["label"].as_str().unwrap_or(id).into(),
            prefixes,
            observed: ((used / limit) * FULL as f64).round() as u64,
            observed_raw: Some(used),
            observed_limit: Some(limit),
            checked_at: now,
            attempted_at: 0,
            through: 0,
            window_start_ms: 0,
            activity_at: now,
            unassigned: 0,
            issue: None,
            last: None,
        }),
    })
}

fn turns(after: Option<i64>) -> anyhow::Result<(i64, Vec<PricedTurn>)> {
    usage::priced_turns(
        &stored_config_path().with_file_name(usage::USAGE_LEDGER_FILENAME),
        after,
    )
}

pub(super) fn capture_cursor(meters: &mut [Meter]) -> anyhow::Result<()> {
    if meters.iter().any(|m| m.sample.is_some()) {
        let (end, _) = turns(None)?;
        for sample in meters.iter_mut().filter_map(|m| m.sample.as_mut()) {
            sample.through = end;
        }
    }
    Ok(())
}

// New links joining an active group need the same attribution boundary. Their
// new grant ID cannot match earlier ledger rows. Never inherit a device's spend.
pub(super) fn align(meters: &mut [Meter], grants: &[super::Grant]) {
    for meter in meters {
        let Some(new) = meter.sample.as_mut() else {
            continue;
        };
        if let Some(old) = grants
            .iter()
            .filter(|g| g.paired_at.is_some())
            .flat_map(|g| &g.meters)
            .filter(|m| m.provider_id == meter.provider_id && m.reset_at == meter.reset_at)
            .filter_map(|m| m.sample.as_ref())
            .find(|s| {
                s.quota_id == new.quota_id && s.prefixes == new.prefixes && !s.idle(new.checked_at)
            })
        {
            new.through = old.through;
            new.checked_at = old.checked_at;
            new.observed = old.observed;
            new.observed_raw = old.observed_raw;
            new.observed_limit = old.observed_limit;
            new.window_start_ms = old.window_start_ms;
        }
    }
}

pub(crate) struct Plan {
    // Election only: no device or usage lock is held over a network call.
    _election: fs::File,
    pub providers: HashSet<String>,
    meters: HashMap<(String, usize), Meter>,
    after: i64,
    started: i64,
}

pub(crate) enum Poll {
    Current,
    InFlight,
    Ready(Plan),
}

pub(crate) fn plan(wake: Option<&str>) -> anyhow::Result<Poll> {
    if !stored_config_path()
        .with_added_extension("devices.json")
        .try_exists()?
    {
        return Ok(Poll::Current);
    }
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(stored_config_path().with_added_extension("quota-poll.lock"))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(Poll::InFlight),
        Err(e) => return Err(e.into()),
    }
    let grants = load()?;
    let started = Utc::now().timestamp();
    let mut providers = HashSet::new();
    let mut recent = HashSet::new();
    for grant in grants.iter().filter(|g| g.paired_at.is_some()) {
        for meter in &grant.meters {
            let (Some(provider), Some(s)) = (&meter.provider_id, &meter.sample) else {
                continue;
            };
            // Avoid a request storm from stale credentials, a second listener
            // on this machine or an immediate post-reload tick.
            if (0..INTERVAL.as_secs() as i64).contains(&(started - s.attempted_at)) {
                recent.insert(provider.clone());
            }
            let due = match wake {
                Some(id) => grant.id == id && (s.unavailable(started) || meter.reset_at <= started),
                None => {
                    !s.idle(started) || grant.paired_at.is_some_and(|at| started - at < IDLE_SECS)
                }
            };
            if due {
                providers.insert(provider.clone());
            }
        }
    }
    providers.retain(|provider| !recent.contains(provider));
    if providers.is_empty() {
        return Ok(Poll::Current);
    }
    let mut meters = HashMap::new();
    let mut after = i64::MAX;
    for grant in grants.into_iter().filter(|g| g.paired_at.is_some()) {
        for (index, meter) in grant.meters.into_iter().enumerate() {
            if let Some(s) = &meter.sample
                && meter
                    .provider_id
                    .as_ref()
                    .is_some_and(|id| providers.contains(id))
            {
                after = after.min(s.through);
                meters.insert((grant.id.clone(), index), meter);
            }
        }
    }
    Ok(Poll::Ready(Plan {
        _election: file,
        providers,
        meters,
        after,
        started,
    }))
}

impl Plan {
    pub(crate) fn finish(mut self, rows: &[Value]) -> anyhow::Result<()> {
        let now = Utc::now().timestamp();
        // Leave zero-delta turns on disk rather than re-reading the same
        // pending history on every heartbeat while an upstream lags.
        let changed = self.meters.values().any(|meter| {
            meter.reset_at <= now
                || meter
                    .sample
                    .as_ref()
                    .zip(meter.provider_id.as_deref())
                    .is_some_and(|(s, id)| {
                        reading(rows, id, &s.quota_id, now)
                            .is_ok_and(|r| r.normalized() > s.observed)
                    })
        });
        let (end, turns) = turns(changed.then_some(self.after))?;
        // Resolve pricing splits outside the publication lock. A long catch-up
        // must not hold up new requests, issuance or concurrent revocations.
        for ((id, _), meter) in &mut self.meters {
            meter.reconcile(id, rows, &turns, end, self.started, now);
        }
        super::update(|grants, _| {
            for grant in grants.iter_mut().filter(|g| g.paired_at.is_some()) {
                for (index, meter) in grant.meters.iter_mut().enumerate() {
                    if meter.sample.is_none() {
                        continue;
                    }
                    if let Some(mut next) = self.meters.remove(&(grant.id.clone(), index)) {
                        if let (Some(old), Some(new)) = (&meter.sample, &mut next.sample) {
                            new.activity_at = old.activity_at;
                        }
                        *meter = next;
                    }
                }
            }
            Ok(())
        })
    }
}

impl Meter {
    fn reconcile(
        &mut self,
        id: &str,
        rows: &[Value],
        turns: &[PricedTurn],
        end: i64,
        started: i64,
        now: i64,
    ) {
        let (Some(provider), Some(s)) = (&self.provider_id, &mut self.sample) else {
            return;
        };
        s.attempted_at = started;
        let Ok(r) = reading(rows, provider, &s.quota_id, now) else {
            s.issue = Some("quota_unavailable".into());
            return;
        };
        if self.reset_at <= now {
            // A sleeping machine may have missed several vendor resets.
            // Without a measured span, the previous reset is the only known
            // boundary of the new window.
            let start = r.row["window_seconds"]
                .as_i64()
                .filter(|n| *n > 0)
                .and_then(|span| r.reset.checked_sub(span))
                .filter(|at| *at <= now)
                .or_else(|| (self.reset_at > 0).then_some(self.reset_at));
            if r.used > 0.0 && start.is_none() {
                s.issue = Some("unknown_boundary".into());
                return;
            }
            s.window_start_ms = start.unwrap_or(now).max(self.reset_at).saturating_mul(1000);
            self.used = 0;
            s.unassigned = 0;
            s.observed = 0;
            s.observed_raw = None;
            s.observed_limit = None;
            s.last = None;
            s.issue = None;
            if r.used == 0.0 {
                s.through = end;
            }
        }
        self.reset_at = r.reset;
        s.checked_at = now;
        if end < s.through
            || end.saturating_sub(s.through) > usage::MAX_TRACKED_TURNS as i64
            || s.issue.as_deref() == Some("ledger_changed")
        {
            s.issue = Some("ledger_changed".into());
            return;
        }
        s.issue = None;
        let current = r.normalized();
        // A changed limit is a quota adjustment, not consumption. Rebase the
        // normalized cursor instead of charging the denominator change.
        if s.observed_limit
            .is_some_and(|limit| (limit - r.limit).abs() > f64::EPSILON)
        {
            s.observed = current;
            s.observed_raw = Some(r.used);
            s.observed_limit = Some(r.limit);
            return;
        }
        // In-window refunds or jitter must never turn into a second charge.
        let delta = current.saturating_sub(s.observed);
        // An unchanged reading is not proof that a request was free. The
        // ledger remains the pending queue until there is a measured debit.
        if delta == 0 {
            s.observed_raw = Some(r.used);
            s.observed_limit = Some(r.limit);
            return;
        }
        let eligible = turns
            .iter()
            .filter(|t| {
                t.id > s.through
                    && t.at_ms >= s.window_start_ms
                    && t.at_ms < r.reset.saturating_mul(1000)
                    && t.provider == *provider
                    && s.includes(&t.model)
            })
            .collect::<Vec<_>>();
        if let Some(charge) = s.allocate(&eligible, id, delta) {
            self.used = self.used.saturating_add(charge);
            s.through = end;
            s.observed = current;
            s.observed_raw = Some(r.used);
            s.observed_limit = Some(r.limit);
        } else {
            s.issue = Some("unpriced".into());
        }
    }
}

impl Sample {
    /// Cumulative rounding conserves the exact observed delta across owners.
    /// Unknown pricing is harmless with one owner, never zero-weight it in a mix.
    fn allocate(&mut self, turns: &[&PricedTurn], id: &str, delta: u64) -> Option<u64> {
        let Some(first) = turns.first() else {
            self.unassigned = self.unassigned.saturating_add(delta);
            return Some(0);
        };
        if !turns.iter().any(|t| t.owner.as_deref() == Some(id)) {
            return Some(0);
        }
        let sole = turns.iter().all(|t| t.owner == first.owner);
        let total = turns
            .iter()
            .map(|t| t.usd.filter(|c| c.is_finite() && *c >= 0.0))
            .sum::<Option<f64>>()
            .filter(|n| n.is_finite() && *n > 0.0);
        if !sole && total.is_none() {
            return None;
        }
        let mut cumulative = 0.0;
        let mut previous = 0;
        let mut charged = 0;
        let mut local = 0;
        let mut mine = 0.0;
        let mut count = 0;
        let mut recent = std::collections::VecDeque::new();
        for (index, turn) in turns.iter().enumerate() {
            let through = if let Some(total) = total {
                cumulative += turn.usd?;
                ((delta as f64 * cumulative / total).round() as u64).min(delta)
            } else {
                (index as u64 + 1) * delta / turns.len() as u64
            };
            let part = through.saturating_sub(previous);
            previous = through;
            if turn.owner.is_none() {
                local += part;
            }
            if turn.owner.as_deref() != Some(id) {
                continue;
            }
            count += 1;
            mine += turn.usd.unwrap_or_default();
            charged += part;
            if recent.len() == RECEIPTS {
                recent.pop_front();
            }
            // A sole owner can be billed exactly at the grant level even
            // when missing prices prevent a split between its own turns.
            recent.push_back(json!({"turn_id":turn.id,"model":turn.model,"usd":turn.usd,
                "points":(total.is_some() || turns.len()==1).then(||points(part))}));
        }
        if count > 0 {
            self.last = Some(
                json!({"at":self.checked_at,"delta":points(delta),"points":points(charged),
                "local_points":points(local),"other_points":points(delta.saturating_sub(local+charged)),
                "basis":if sole{"single_owner"}else{"usd"},"requests":count,"total_requests":turns.len(),
                "usd":total.map(|_|mine),"total_usd":total,"turns":recent}),
            );
        }
        Some(charged)
    }
}
