//! Aggregated calendar usage for the sandboxed page bridge.

use std::collections::BTreeMap;

use anyhow::{Context, ensure};
use jiff::{
    Timestamp, ToSpan,
    civil::{Date, date},
    tz::TimeZone,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::usage::{self, DailyUsageMetrics as Metrics};

const DAY_MS: i64 = 86_400_000;
// The usage store indexes days from the Unix epoch in UTC.
const USAGE_EPOCH_DAY: Date = date(1970, 1, 1);
const HISTORY_DAYS: i32 = 53 * 7;
const MAX_GROUPS: usize = 12;

#[derive(Default)]
struct Agent {
    totals: Metrics,
    models: BTreeMap<(String, String), Metrics>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DayModel<'a> {
    model: String,
    provider: String,
    provider_name: &'a str,
    icon: &'static str,
    #[serde(flatten)]
    totals: Metrics,
}

fn add(total: &mut Metrics, row: Metrics) {
    total.calls = total.calls.saturating_add(row.calls);
    total.errors = total.errors.saturating_add(row.errors);
    total.input = total.input.saturating_add(row.input);
    total.output = total.output.saturating_add(row.output);
    total.cache_read = total.cache_read.saturating_add(row.cache_read);
    total.cache_write = total.cache_write.saturating_add(row.cache_write);
    total.reasoning = total.reasoning.saturating_add(row.reasoning);
    total.unpriced = total.unpriced.saturating_add(row.unpriced);
    total.cache_unknown = total.cache_unknown.saturating_add(row.cache_unknown);
    total.cost += row.cost;
}

fn residual(total: Metrics, recent: Metrics) -> Metrics {
    Metrics {
        calls: total.calls.saturating_sub(recent.calls),
        errors: total.errors.saturating_sub(recent.errors),
        input: total.input.saturating_sub(recent.input),
        output: total.output.saturating_sub(recent.output),
        cache_read: total.cache_read.saturating_sub(recent.cache_read),
        cache_write: total.cache_write.saturating_sub(recent.cache_write),
        unpriced: total.unpriced.saturating_sub(recent.unpriced),
        cost: (total.cost - recent.cost).max(0.0),
        ..Metrics::default()
    }
}

fn client_face<'a>(
    client: Option<&str>,
    names: &'a BTreeMap<String, String>,
) -> (&'a str, &'a str) {
    client
        .and_then(|client| {
            names.get_key_value(client).or_else(|| {
                names
                    .iter()
                    .find(|(_, name)| name.eq_ignore_ascii_case(client))
            })
        })
        .map_or(("", ""), |(id, name)| (id.as_str(), name.as_str()))
}

fn add_agent<'a>(
    agents: &mut BTreeMap<&'a str, Agent>,
    id: &'a str,
    model: (String, String),
    metrics: Metrics,
) {
    let agent = agents.entry(id).or_default();
    add(&mut agent.totals, metrics);
    add(agent.models.entry(model).or_default(), metrics);
}

fn amount(metrics: Metrics) -> u64 {
    metrics
        .input
        .saturating_add(metrics.output)
        .saturating_add(metrics.cache_read)
}

fn display_currency(
    currency: Option<&str>,
    rate: Option<&Value>,
) -> anyhow::Result<(&'static str, f64)> {
    match currency.unwrap_or("USD") {
        "USD" if rate.is_none() => Ok(("USD", 0.0)),
        "CNY" => {
            let rate = rate
                .and_then(Value::as_f64)
                .filter(|rate| rate.is_finite() && *rate > 0.0)
                .context("CNY display requires a positive CNY-per-USD rate")?;
            Ok(("CNY", rate))
        }
        _ => anyhow::bail!("usage day currency must be USD or CNY with a rate"),
    }
}

fn date_param(date: &str) -> anyhow::Result<Date> {
    ensure!(date.len() == 10, "usage day date must use YYYY-MM-DD");
    let parsed: Date = date.parse().context("usage day date must use YYYY-MM-DD")?;
    ensure!(
        parsed.to_string() == date,
        "usage day date must use YYYY-MM-DD"
    );
    Ok(parsed)
}

fn day_index(day: Date) -> i64 {
    i64::from((day - USAGE_EPOCH_DAY).get_days())
}

pub(super) fn usage_day(
    date: Option<&str>,
    from: Option<&str>,
    tz: Option<&str>,
    currency: Option<&str>,
    rate: Option<&Value>,
) -> anyhow::Result<Value> {
    let (currency, rate) = display_currency(currency, rate)?;
    let zone_name = tz.filter(|zone| !zone.is_empty()).unwrap_or("UTC");
    let zone = TimeZone::get(zone_name).context("usage day tz must be an IANA time zone")?;
    ensure!(
        jiff::tz::db()
            .available()
            .any(|name| name.as_str() == zone_name),
        "usage day tz must be an IANA time zone"
    );
    let today = zone.to_datetime(Timestamp::now()).date();
    let date = date
        .filter(|date| !date.is_empty())
        .map(date_param)
        .transpose()?
        .unwrap_or(today);
    ensure!(date <= today, "usage day date is after today");
    let all = from == Some("all");
    let mut from = from
        .filter(|from| !from.is_empty() && *from != "all")
        .map(date_param)
        .transpose()?
        .unwrap_or(date);
    ensure!(from <= date, "usage day from is after date");
    let history_start = date.saturating_sub((HISTORY_DAYS - 1).days());
    let low = if all {
        0
    } else {
        day_index(history_start.min(from))
    };
    let high = day_index(date);
    let path = crate::config::stored_config_path();
    let state_dir = path.parent().context("missing usage state directory")?;
    let utc = zone_name == "UTC";
    let mut names = crate::gateway_access::AGENT_VERSION_IDS
        .into_iter()
        .filter_map(|id| {
            crate::application::agents::agent_name(id)
                .ok()
                .map(|name| (id.to_owned(), name.to_owned()))
        })
        .collect::<BTreeMap<_, _>>();
    for plugin in
        super::enabled_agent_plugins().map_err(|_| anyhow::anyhow!("cannot read agent labels"))?
    {
        if let Some(agent) = plugin.manifest.capabilities.agent {
            names.insert(agent.id, agent.name);
        }
    }
    let mut agents = BTreeMap::new();
    let mut daily = BTreeMap::<Date, Metrics>::new();
    let mut recent_utc = BTreeMap::<(i64, String, String), Metrics>::new();
    let mut earliest_retained = None;
    // Give local zones a day on either side of the requested boundaries.
    usage::scan_daily_usage_turns(state_dir, (low - 1) * DAY_MS, (high + 2) * DAY_MS, |turn| {
        let Ok(at) = Timestamp::from_millisecond(turn.at_ms) else {
            return;
        };
        let local_date = zone.to_datetime(at).date();
        if local_date > date {
            return;
        }
        earliest_retained =
            Some(earliest_retained.map_or(local_date, |first: Date| first.min(local_date)));
        let usage::DailyUsageTurn {
            provider,
            model,
            client,
            metrics,
            ..
        } = turn;
        if local_date >= from || all {
            add_agent(
                &mut agents,
                client_face(client.as_deref(), &names).0,
                (provider.clone(), model.clone()),
                metrics,
            );
        }
        if utc {
            add(
                recent_utc
                    .entry((day_index(local_date), provider, model))
                    .or_default(),
                metrics,
            );
        }
        if local_date >= history_start {
            add(daily.entry(local_date).or_default(), metrics);
        }
    })
    .map_err(|_| anyhow::anyhow!("cannot read retained day usage"))?;

    if utc {
        usage::scan_daily_usage(state_dir, low, high, |day, provider, model, metrics| {
            let Ok(at) = Timestamp::from_millisecond(day.saturating_mul(DAY_MS)) else {
                return;
            };
            let day_date = TimeZone::UTC.to_datetime(at).date();
            if all {
                from = from.min(day_date);
            }
            let rest = residual(
                metrics,
                recent_utc
                    .remove(&(day, provider.clone(), model.clone()))
                    .unwrap_or_default(),
            );
            if day_date >= from
                && (rest.calls > 0
                    || rest.errors > 0
                    || amount(rest) > 0
                    || rest.cache_write > 0
                    || rest.cost > 0.0)
            {
                add_agent(&mut agents, "", (provider, model), rest);
            }
            if day_date >= history_start {
                add(daily.entry(day_date).or_default(), rest);
            }
        })
        .map_err(|_| anyhow::anyhow!("cannot read daily usage totals"))?;
    }
    if all && let Some(first) = earliest_retained {
        from = from.min(first);
    }
    let providers = super::page::page_providers()?;
    let mut totals = Metrics::default();
    let mut agents = agents.into_iter().collect::<Vec<_>>();
    for (_, agent) in &agents {
        add(&mut totals, agent.totals);
    }
    agents.sort_by(|(a, x), (b, y)| {
        amount(y.totals)
            .cmp(&amount(x.totals))
            .then_with(|| a.cmp(b))
    });
    let more_agents = agents.len().saturating_sub(MAX_GROUPS);
    let mut icons = BTreeMap::new();
    let mut rows = Vec::new();
    for (id, agent) in agents.into_iter().take(MAX_GROUPS) {
        let mut models = agent.models.into_iter().collect::<Vec<_>>();
        models.sort_by(|(a, x), (b, y)| amount(*y).cmp(&amount(*x)).then_with(|| a.cmp(b)));
        let more_models = models.len().saturating_sub(MAX_GROUPS);
        let models = models
            .into_iter()
            .take(MAX_GROUPS)
            .map(|((provider, model), totals)| {
                let (provider_name, icon) = providers
                    .get(&provider)
                    .map_or(("", "generic"), |(name, icon)| (name.as_str(), *icon));
                if let Some(data) = super::page::page_icon(icon) {
                    icons.entry(icon).or_insert(data);
                }
                DayModel {
                    model,
                    provider,
                    provider_name,
                    icon,
                    totals,
                }
            })
            .collect::<Vec<_>>();
        let mut row = serde_json::to_value(agent.totals)?;
        row["id"] = json!(id);
        row["name"] = json!(client_face(Some(id), &names).1);
        row["icon"] = if let Some(data) = super::page::page_icon(id) {
            icons.entry(id).or_insert(data);
            json!(id)
        } else {
            json!("generic")
        };
        row["moreModels"] = json!(more_models);
        row["models"] = json!(models);
        rows.push(row);
    }
    let days = daily.into_iter().filter(|(_, row)| row.calls > 0).map(|(date, row)| {
        json!({"date": date.to_string(), "calls": row.calls, "tokens": amount(row), "cost": row.cost})
    }).collect::<Vec<_>>();
    let mut result = serde_json::to_value(totals)?;
    result["from"] = json!(from.to_string());
    result["date"] = json!(date.to_string());
    result["today"] = json!(today.to_string());
    result["agents"] = json!(rows);
    result["moreAgents"] = json!(more_agents);
    result["days"] = json!(days);
    result["icons"] = json!(icons);
    result["currency"] = json!(currency);
    result["rate"] = json!(rate);
    result["zone"] = json!(zone_name);
    result["retainedTurnsOnly"] = json!(!utc);
    result["retainedFrom"] = json!(earliest_retained.map(|day| day.to_string()));
    Ok(result)
}
