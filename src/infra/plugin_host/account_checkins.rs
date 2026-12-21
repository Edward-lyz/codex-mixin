use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::Context;
use jiff::{
    Timestamp, ToSpan,
    civil::Time,
    tz::{AmbiguousOffset, Offset, TimeZone},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{
    LoadedPlugin,
    store::{checkin_account_ref, credential_snapshot, load_plugin_secrets},
};

// Check-in ledger days use Beijing's fixed billing offset.
const BEIJING_UTC_OFFSET_HOURS: i8 = 8;

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Entry {
    pub account_ref: String,
    pub day: String,
    pub outcome: Option<Outcome>,
    pub retry_at_ms: u64,
    pub notice: Option<Notice>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub other_profiles: BTreeMap<String, PriorAttempt>,
    #[serde(default)]
    pub credit: Option<f64>,
    #[serde(default)]
    pub streak: Option<u32>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct PriorAttempt {
    pub day: String,
    pub outcome: Option<Outcome>,
    pub retry_at_ms: u64,
    pub notice: Option<Notice>,
    #[serde(default)]
    pub credit: Option<f64>,
    #[serde(default)]
    pub streak: Option<u32>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Claimed,
    Done,
    Inactive,
    Ineligible,
    Unsupported,
    Captcha,
    ActionRequired,
    CredentialExpired,
    Failed,
    Busy,
}

impl Outcome {
    pub(crate) fn settled(self) -> bool {
        !matches!(self, Self::Failed | Self::Busy | Self::CredentialExpired)
    }
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SignInState {
    Ending,
    SignedOut,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Notice {
    pub state: SignInState,
    pub expires_at_ms: Option<u64>,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Controls {
    pub schedule: Option<Schedule>,
    #[serde(default)]
    pub disabled_accounts: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Schedule {
    time: String,
    timezone: String,
}

impl Schedule {
    pub(crate) fn parse(at: &str, zone: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            at.len() == 5 && at.as_bytes()[2] == b':',
            "check-in time requires HH:MM"
        );
        Time::strptime("%H:%M", at).context("invalid check-in time")?;
        TimeZone::get(zone).context("invalid IANA time zone")?;
        anyhow::ensure!(
            jiff::tz::db().available().any(|name| name.as_str() == zone),
            "invalid IANA time zone"
        );
        Ok(Self {
            time: at.to_owned(),
            timezone: zone.to_owned(),
        })
    }

    fn gate_open(&self, now: Timestamp, beijing: Offset) -> anyhow::Result<bool> {
        let time = Time::strptime("%H:%M", &self.time).context("invalid check-in time")?;
        let timezone = TimeZone::get(&self.timezone).context("invalid IANA time zone")?;
        anyhow::ensure!(
            jiff::tz::db()
                .available()
                .any(|name| name.as_str() == self.timezone),
            "invalid IANA time zone"
        );
        let day = beijing.to_datetime(now).date();
        let start = beijing
            .to_timestamp(day.to_datetime(Time::MIN))
            .context("cannot determine check-in day start")?;
        let next = beijing.to_timestamp(day.tomorrow()?.to_datetime(Time::MIN))?;
        let local = timezone.to_datetime(start).date();
        for offset in 0..=1 {
            let date = local
                .checked_add(offset.days())
                .context("invalid check-in date")?;
            let candidate = timezone.to_ambiguous_timestamp(date.to_datetime(time));
            if matches!(candidate.offset(), AmbiguousOffset::Gap { .. }) {
                continue;
            }
            let at = candidate.earlier()?;
            if (start..next).contains(&at) {
                return Ok(now >= at);
            }
        }
        // Keep one opportunity per Beijing day even when a DST jump removes
        // the configured local clock time.
        Ok(true)
    }
}

pub(crate) fn day_and_gate(now_ms: u64, controls: &Controls) -> anyhow::Result<(String, bool)> {
    let offset =
        Offset::from_hours(BEIJING_UTC_OFFSET_HOURS).context("invalid check-in time zone")?;
    let now =
        Timestamp::from_millisecond(i64::try_from(now_ms)?).context("invalid check-in time")?;
    let open = controls
        .schedule
        .as_ref()
        .map(|schedule| schedule.gate_open(now, offset))
        .transpose()?
        .unwrap_or(true);
    Ok((offset.to_datetime(now).date().to_string(), open))
}

pub(crate) fn controls_path(root: &Path, id: &str) -> PathBuf {
    root.join("account-checkins")
        .join(format!("{id}.settings.json"))
}

pub(crate) fn ledger_path(root: &Path, id: &str) -> PathBuf {
    root.join("account-checkins").join(format!("{id}.json"))
}

pub(crate) fn read<T: Default + DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn write(path: &Path, state: &impl Serialize) -> anyhow::Result<()> {
    crate::platform::ensure_owner_only_dir(
        path.parent().context("missing check-in state directory")?,
    )?;
    crate::platform::write_owner_only(path, &serde_json::to_vec(state)?)
}

pub(crate) fn status(root: &Path, plugin: &LoadedPlugin) -> anyhow::Result<Value> {
    let id = &plugin.manifest.id;
    let controls: Controls = read(&controls_path(root, id))?;
    let entries: BTreeMap<String, Entry> = read(&ledger_path(root, id))?;
    let secrets = load_plugin_secrets(root, id)?;
    let mut accounts = Vec::new();
    for key in plugin.credential_keys("auth.checkin")? {
        if !secrets
            .get(&key)
            .is_some_and(|value| !value.trim().is_empty())
        {
            continue;
        }
        let snapshot = credential_snapshot(root, id, &key)?;
        let account = checkin_account_ref(id, &key, &snapshot);
        let entry = entries
            .get(&key)
            .filter(|entry| entry.account_ref == account);
        let previous = entries
            .get(&key)
            .and_then(|item| item.other_profiles.get(&account));
        accounts.push(json!({"slot":key,"account_ref":account,
            "enabled": !controls.disabled_accounts.contains(&account),
            "day": entry.map(|entry| &entry.day).or_else(|| previous.map(|entry| &entry.day)),
            "outcome": entry.and_then(|entry| entry.outcome).or_else(|| previous.and_then(|entry| entry.outcome)),
            "credit": entry.and_then(|entry| entry.credit).or_else(|| previous.and_then(|entry| entry.credit)),
            "streak": entry.and_then(|entry| entry.streak).or_else(|| previous.and_then(|entry| entry.streak)),
            "retry_at_ms": entry.filter(|entry| !entry.outcome.is_some_and(Outcome::settled)).map(|entry| entry.retry_at_ms)
        }));
    }
    let settings = super::effective_settings(&plugin.manifest, &plugin.record.settings);
    Ok(
        json!({"plugin_id":id,"plugin_enabled":plugin.record.enabled,
        "auto_checkin": settings.get("auto_checkin").and_then(Value::as_bool)==Some(true),
        "schedule": controls.schedule, "accounts": accounts}),
    )
}
