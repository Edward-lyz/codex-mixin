use std::io::{BufWriter, Write as _};
use std::time::Duration;

use codex_mixin::application::usage::{OfflineTurnOptions, offline_turns};
use codex_mixin::config::GatewayConfig;
use codex_mixin::error::ErrorReason;
use serde::de::{Error as _, SeqAccess, Visitor};
use serde::ser::SerializeSeq as _;
use serde::{Deserialize, Deserializer as _, Serialize, Serializer as _};

use crate::cli::runtime::*;

pub(in crate::cli) async fn warmup_status(json_output: bool) -> anyhow::Result<()> {
    let body = gateway_get("/v1/warmup", "").await?;
    let value: serde_json::Value = serde_json::from_slice(&body)?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    for (kind, rows) in [("cache", &value["cache"]), ("quota", &value["quota"])] {
        let rows = rows
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("invalid {kind} warmup status"))?;
        println!("{kind} warmup: {} entries", rows.len());
        for row in rows {
            println!("{}", row);
        }
    }
    Ok(())
}

pub(crate) async fn usage(
    json_output: bool,
    days: Option<u64>,
    remote: Option<&str>,
    provider: Option<&str>,
) -> anyhow::Result<()> {
    let query = days.map(|days| format!("days={days}")).unwrap_or_default();
    let body = match remote {
        Some(id) => codex_mixin::application::provider::remote::usage(id, days, false).await?,
        None => gateway_get("/v1/usage", &query).await?,
    };
    let mut rows: Vec<ProviderTokenUsageRow> = serde_json::from_slice(&body)?;
    drop(body);
    // Totals already have one row per provider and model. Select those rows
    // here so this CLI also works with gateways that predate the filter.
    if let Some(provider) = provider {
        rows.retain(|row| provider_matches(&row.provider_id, provider));
    }
    if json_output {
        let mut out = BufWriter::new(std::io::stdout().lock());
        serde_json::to_writer_pretty(&mut out, &rows)?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }
    if rows.is_empty() {
        println!("no provider token usage recorded");
        return Ok(());
    }
    for row in rows {
        let [requests, input, cached, creation, output] = [
            row.request_count,
            row.input_tokens,
            row.cache_read_tokens,
            row.cache_creation_tokens,
            row.output_tokens,
        ]
        .map(|count| {
            crate::cli::COUNT_UNITS
                .iter()
                .find(|(scale, _)| count >= *scale - *scale / 20_000)
                .map_or_else(
                    || count.to_string(),
                    |(scale, suffix)| format!("{:.1}{suffix}", count as f64 / *scale as f64),
                )
        });
        let cache_hit = row
            .cache_hit_percent
            .map(|percent| format!(", cache hit {percent:.1}%"))
            .unwrap_or_default();
        let errors = if row.error_count > 0 {
            format!(", {} failed", row.error_count)
        } else {
            String::new()
        };
        let cost = cost_note(row.estimated_cost_usd);
        let unpriced = if row.unpriced_request_count > 0 {
            format!(", {} unpriced requests", row.unpriced_request_count)
        } else {
            String::new()
        };
        println!(
            "{}/{}: {} requests, {} uncached input tokens, {} cached tokens, {} cache creation tokens, {} output tokens{cache_hit}{errors}{cost}{unpriced}",
            row.provider_id, row.model_id, requests, input, cached, creation, output
        );
    }
    Ok(())
}

/// GETs a usage endpoint from the running gateway and returns the raw body.
async fn gateway_get(path: &str, query: &str) -> anyhow::Result<bytes::Bytes> {
    let runtime = load_runtime_metadata()?
        .ok_or_else(|| ErrorReason::GatewayNotRunning.error("gateway is not running"))?;
    if !pid_is_running(runtime.pid)? {
        anyhow::bail!(ErrorReason::GatewayNotRunning.error("gateway is not running"));
    }
    let config = GatewayConfig::from_stored_config()?;
    let address = codex_mixin::config::client_address(runtime.bind);
    let mut url = reqwest::Url::parse(&format!("http://{address}{path}"))?;
    if !query.is_empty() {
        url.set_query(Some(query));
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let mut request = client.get(url);
    if let Some(key) = config.gateway_api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    let status = response.status();
    let body = response.bytes().await?;
    if !status.is_success() {
        let body = String::from_utf8_lossy(&body);
        anyhow::bail!("usage gateway request failed ({status}): {body}");
    }
    Ok(body)
}

pub(crate) async fn usage_daily(
    json_output: bool,
    days: Option<u64>,
    remote: Option<&str>,
    provider: Option<&str>,
) -> anyhow::Result<()> {
    let query = days.map(|days| format!("days={days}")).unwrap_or_default();
    let body = match remote {
        Some(id) => codex_mixin::application::provider::remote::usage(id, days, true).await?,
        None => gateway_get("/v1/usage/daily", &query).await?,
    };
    if json_output {
        return print_usage_json(&body, provider);
    }
    let mut rows: Vec<serde_json::Value> = serde_json::from_slice(&body)?;
    drop(body);
    if let Some(provider) = provider {
        rows.retain(|row| {
            row["provider_id"]
                .as_str()
                .is_some_and(|id| provider_matches(id, provider))
        });
    }
    if rows.is_empty() {
        println!("no provider token usage recorded");
        return Ok(());
    }
    for row in rows {
        let day = row["day"]
            .as_i64()
            .and_then(|day| chrono::DateTime::from_timestamp(day * 86_400, 0))
            .map_or("?".to_owned(), |date| date.format("%Y-%m-%d").to_string());
        let [requests, input, cached, output] = [
            "request_count",
            "input_tokens",
            "cache_read_tokens",
            "output_tokens",
        ]
        .map(|key| {
            row[key].as_u64().map_or_else(
                || row[key].to_string(),
                |count| {
                    crate::cli::COUNT_UNITS
                        .iter()
                        .find(|(scale, _)| count >= *scale - *scale / 20_000)
                        .map_or_else(
                            || count.to_string(),
                            |(scale, suffix)| {
                                format!("{:.1}{suffix}", count as f64 / *scale as f64)
                            },
                        )
                },
            )
        });
        let errors = row["error_count"]
            .as_u64()
            .filter(|count| *count > 0)
            .map(|count| format!(", {count} failed"))
            .unwrap_or_default();
        let cost = cost_note(row["estimated_cost_usd"].as_f64());
        let unpriced = row["unpriced_request_count"]
            .as_u64()
            .filter(|count| *count > 0)
            .map(|count| format!(", {count} unpriced requests"))
            .unwrap_or_default();
        println!(
            "{day} {}/{}: {} requests, {} input, {} cached, {} output{errors}{cost}{unpriced}",
            row["provider_id"].as_str().unwrap_or("?"),
            row["model_id"].as_str().unwrap_or("?"),
            requests,
            input,
            cached,
            output,
        );
    }
    Ok(())
}

pub(crate) async fn usage_turns(
    json_output: bool,
    days: Option<u64>,
    provider: Option<&str>,
    limit: Option<usize>,
    since_ms: Option<u64>,
    until_ms: Option<u64>,
) -> anyhow::Result<()> {
    let mut query = reqwest::Url::parse("http://query.invalid/")?;
    {
        let mut pairs = query.query_pairs_mut();
        if let Some(days) = days {
            pairs.append_pair("days", &days.to_string());
        }
        if let Some(provider) = provider {
            pairs.append_pair("provider", provider);
        }
        if let Some(limit) = limit {
            pairs.append_pair("limit", &limit.to_string());
        }
        if let Some(since_ms) = since_ms {
            pairs.append_pair("since_ms", &since_ms.to_string());
        }
        if let Some(until_ms) = until_ms {
            pairs.append_pair("until_ms", &until_ms.to_string());
        }
    }
    let body = gateway_get("/v1/usage/turns", query.query().unwrap_or("")).await?;
    if json_output {
        return print_usage_json(&body, None);
    }
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&body)?;
    drop(body);
    if rows.is_empty() {
        println!("no turns recorded");
    }
    for row in rows {
        println!("{}", turn_line(&row));
    }
    Ok(())
}

pub(crate) async fn usage_offline_turns(
    json_output: bool,
    options: OfflineTurnOptions,
) -> anyhow::Result<()> {
    let report = tokio::task::spawn_blocking(move || {
        serde_json::to_value(offline_turns(&state_dir(), options)?).map_err(anyhow::Error::from)
    })
    .await??;
    if json_output {
        // Keep the same sorted keys and whitespace without a second full report.
        let mut out = BufWriter::new(std::io::stdout().lock());
        serde_json::to_writer_pretty(&mut out, &report)?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }
    if let Some(agents) = report["unreadable_agents"].as_array() {
        for agent in agents.iter().filter_map(serde_json::Value::as_str) {
            eprintln!("warning: some {agent} session logs could not be read");
        }
    }
    let rows = report["turns"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("invalid offline turns"))?;
    if rows.is_empty() {
        println!("no turns recorded");
    }
    for row in rows {
        println!("{}", turn_line(row));
    }
    Ok(())
}

// As with turns and time buckets, a gateway id includes its children.
// Requiring the slash keeps similarly named providers independent.
fn provider_matches(owner: &str, provider: &str) -> bool {
    owner == provider
        || owner
            .split_once('/')
            .is_some_and(|(gateway, _)| gateway == provider)
}

fn print_usage_json(body: &[u8], provider: Option<&str>) -> anyhow::Result<()> {
    struct UsageRows<'a> {
        output: &'a mut Vec<u8>,
        provider: Option<&'a str>,
    }

    impl<'de> Visitor<'de> for UsageRows<'_> {
        type Value = ();

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a sequence")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut rows: A) -> Result<(), A::Error> {
            // Keep the same key ordering and indentation with only one parsed row live.
            let mut serializer = serde_json::Serializer::pretty(self.output);
            let mut sequence = serializer.serialize_seq(None).map_err(A::Error::custom)?;
            while let Some(row) = rows.next_element::<serde_json::Value>()? {
                if self.provider.is_some_and(|id| {
                    row["provider_id"]
                        .as_str()
                        .is_none_or(|owner| !provider_matches(owner, id))
                }) {
                    continue;
                }
                sequence.serialize_element(&row).map_err(A::Error::custom)?;
            }
            sequence.end().map_err(A::Error::custom)
        }
    }

    // Don't emit a partial document if the gateway response is invalid or truncated.
    let mut output = Vec::with_capacity(body.len());
    let mut decoder = serde_json::Deserializer::from_slice(body);
    decoder.deserialize_seq(UsageRows {
        output: &mut output,
        provider,
    })?;
    decoder.end()?;
    output.push(b'\n');
    std::io::stdout().lock().write_all(&output)?;
    Ok(())
}

pub(crate) async fn usage_series(
    json_output: bool,
    window: Option<&str>,
    provider: Option<&str>,
    by_provider: bool,
    remote: Option<&str>,
) -> anyhow::Result<()> {
    let body = if let Some(id) = remote {
        codex_mixin::application::provider::remote::usage_series(
            id,
            window.unwrap_or("1h"),
            by_provider,
        )
        .await?
    } else {
        let mut query = reqwest::Url::parse("http://query.invalid/")?;
        {
            let mut pairs = query.query_pairs_mut();
            if let Some(window) = window {
                pairs.append_pair("window", window);
            }
            if let Some(provider) = provider {
                pairs.append_pair("provider", provider);
            }
            if by_provider {
                pairs.append_pair("by_provider", "true");
            }
        }
        gateway_get("/v1/usage/series", query.query().unwrap_or("")).await?
    };
    if json_output {
        return print_usage_json(&body, None);
    }
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&body)?;
    drop(body);
    if rows.is_empty() {
        println!("no provider token usage recorded");
        return Ok(());
    }
    for row in rows {
        let at = row["bucket_start_ms"]
            .as_i64()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map_or_else(
                || "?".to_owned(),
                |dt| {
                    dt.with_timezone(&chrono::Local)
                        .format("%m-%d %H:%M:%S")
                        .to_string()
                },
            );
        let provider_note = row["provider_id"]
            .as_str()
            .map(|id| format!(" [{id}]"))
            .unwrap_or_default();
        println!(
            "{at}{provider_note}: {} requests, {} errors, {} cached",
            row["requests"].as_u64().unwrap_or(0),
            row["errors"].as_u64().unwrap_or(0),
            row["cached_requests"].as_u64().unwrap_or(0),
        );
    }
    Ok(())
}

fn turn_line(row: &serde_json::Value) -> String {
    let text = |key: &str| row[key].as_str().unwrap_or("?").to_owned();
    let count = |key: &str| {
        row[key].as_u64().map_or_else(
            || "-".to_owned(),
            |count| {
                crate::cli::COUNT_UNITS
                    .iter()
                    .find(|(scale, _)| count >= *scale - *scale / 20_000)
                    .map_or_else(
                        || count.to_string(),
                        |(scale, suffix)| format!("{:.1}{suffix}", count as f64 / *scale as f64),
                    )
            },
        )
    };
    let cache = row["cache_hit_percent"]
        .as_f64()
        .map_or("-".to_owned(), |percent| format!("{percent:.1}%"));
    let model = match (
        row["returned_model"].as_str(),
        row["model_matches"].as_bool(),
    ) {
        (Some(returned), Some(false)) => format!(" (returned {returned})"),
        _ => String::new(),
    };
    let failure = match (row["status"].as_str(), row["error"].as_str()) {
        (Some("failed"), Some(error)) => format!(" [failed: {error}]"),
        (Some("failed"), None) => " [failed]".to_owned(),
        _ => String::new(),
    };
    let cost = row["estimated_cost_usd"]
        .as_f64()
        .map_or(String::new(), |cost| format!(", est. {}", format_usd(cost)));
    let source = if row["source"].as_str() == Some("local_session") {
        format!(
            "{} [local session]",
            row["client"].as_str().unwrap_or("Agent")
        )
    } else if row["provider_id"]
        .as_str()
        .is_some_and(|id| id.contains('/'))
    {
        format!("{} -> {}", text("catalog_slug"), text("provider_id"))
    } else {
        text("provider_id")
    };
    format!(
        "{} {}/{}{model}{failure}: input {}, cached {} ({cache}), output {}, reasoning {}{cost}",
        row["session_display"]
            .as_str()
            .unwrap_or_else(|| row["session"].as_str().unwrap_or("?")),
        source,
        row["upstream_model_id"]
            .as_str()
            .filter(|model| !model.is_empty())
            .unwrap_or("-"),
        count("input_tokens"),
        count("cache_read_tokens"),
        count("output_tokens"),
        count("reasoning_tokens"),
    )
}

#[derive(Deserialize, Serialize)]
struct ProviderTokenUsageRow {
    provider_id: String,
    model_id: String,
    request_count: u64,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    output_tokens: u64,
    cache_hit_percent: Option<f64>,
    // Older gateways supply only the per-row rate, with no sample weights.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_uncached_input_tokens: Option<u64>,
    average_ttft_ms: Option<f64>,
    output_tps: Option<f64>,
    /// Absent from gateways that predate failure accounting.
    #[serde(default)]
    error_count: u64,
    /// Absent from gateways that predate cost estimates.
    #[serde(default)]
    estimated_cost_usd: Option<f64>,
    #[serde(default)]
    unpriced_request_count: u64,
}

/// A list-price estimate, with more digits below a cent so small replies
/// do not all read as zero.
fn format_usd(amount: f64) -> String {
    if amount >= 1.0 || amount == 0.0 {
        format!("${amount:.2}")
    } else if amount < 0.0001 {
        "<$0.0001".to_owned()
    } else {
        format!("${amount:.4}")
    }
}

fn cost_note(cost: Option<f64>) -> String {
    cost.map_or(String::new(), |cost| format!(", est. {}", format_usd(cost)))
}
