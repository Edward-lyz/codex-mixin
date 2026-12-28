//! Offline request lists for the CLI and desktop. Local calls are never
//! imported into the gateway ledger, aggregates, or HTTP usage endpoints.

use std::collections::HashMap;
use std::path::Path;

use anyhow::ensure;
use serde::Serialize;

use crate::clients::local_usage::{LocalAgent, LocalCall, read_calls};
use crate::usage::{
    ANONYMOUS_SESSION, DEFAULT_TURN_LIMIT, MAX_TRACKED_TURNS, MAX_TURN_PAGE, TurnQuery, TurnStatus,
    TurnUsage, first_day_start_ms, model_matches, read_ledger_turns, session_tag, signature,
};

// Match the default week view for native logs; the caller can supply dates.
const DEFAULT_LOCAL_DAYS: u64 = 7;
// With a conversation match, Claude timestamps can mark the first streamed
// message rather than the end. Without it, require a much closer timestamp.
const SAME_SESSION_WINDOW_MS: u64 = 120_000;
const CLOSE_REPLY_WINDOW_MS: u64 = 5_000;

pub struct OfflineTurnOptions {
    pub days: Option<u64>,
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub provider_id: Option<String>,
    pub limit: Option<usize>,
    pub agent: Option<String>,
    pub include_local: bool,
}

#[derive(Serialize)]
struct ListedTurn {
    #[serde(flatten)]
    turn: TurnUsage,
    source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_call_id: Option<String>,
}

#[derive(Default, Serialize)]
struct OfflineTurnReport {
    turns: Vec<ListedTurn>,
    unreadable_agents: Vec<&'static str>,
}

/// Agent labels and artwork IDs used by the bundled desktop's Agent selector.
pub fn local_agents() -> impl Serialize {
    LocalAgent::ALL.map(|agent| serde_json::json!({ "id": agent.id(), "client": agent.client() }))
}

/// Runs on the CLI's blocking worker. Returns a newest-first projection of the
/// on-disk gateway ledger and, when explicitly requested, native session logs.
pub fn offline_turns(
    state_dir: &Path,
    options: OfflineTurnOptions,
) -> anyhow::Result<impl Serialize> {
    let limit = options.limit.unwrap_or(DEFAULT_TURN_LIMIT);
    ensure!(
        (1..=MAX_TURN_PAGE).contains(&limit),
        "usage turn limit must be between 1 and {MAX_TURN_PAGE}"
    );
    ensure!(
        !options.include_local || options.provider_id.is_none(),
        "local Agent records do not have a Mixin provider"
    );
    let since_ms = match (options.since_ms, options.days) {
        (Some(since), _) => Some(since),
        (None, Some(days)) => {
            ensure!(
                (1..=crate::usage::MAX_USAGE_DAYS).contains(&days),
                "usage days must be between 1 and 3650"
            );
            Some(first_day_start_ms(days))
        }
        (None, None) => None,
    };
    let local_agent = options.agent.as_deref().and_then(LocalAgent::from_label);
    let client = local_agent
        .map(|agent| agent.client().to_owned())
        .or(options.agent);
    let mut gateway = read_ledger_turns(
        state_dir,
        &TurnQuery {
            since_ms,
            until_ms: options.until_ms,
            provider_id: options.provider_id,
            client: client.clone(),
            limit,
        },
        None,
    )?;
    crate::clients::session_titles::fill_gateway_titles(&mut gateway);
    let mut rows: Vec<_> = gateway
        .into_iter()
        .map(|turn| ListedTurn {
            turn,
            source: "gateway",
            local_call_id: None,
        })
        .collect();

    if !options.include_local {
        return Ok(OfflineTurnReport {
            turns: rows,
            ..OfflineTurnReport::default()
        });
    }
    let mut local = Vec::new();
    let mut unreadable_agents = Vec::new();
    let home = crate::platform::home_dir_required();
    let local_since = since_ms.unwrap_or_else(|| first_day_start_ms(DEFAULT_LOCAL_DAYS));
    for agent in LocalAgent::ALL {
        if client
            .as_deref()
            .is_none_or(|selected| selected == agent.client())
        {
            if let Ok(home) = &home {
                let read = read_calls(agent, home, local_since, options.until_ms);
                local.extend(read.calls);
                if !read.incomplete {
                    continue;
                }
            }
            unreadable_agents.push(agent.client());
        }
    }
    // Numeric order matches the fixed-width hexadecimal suffix of the public ID.
    local.sort_unstable_by_key(|call| (call.at_ms, call.agent.id(), call.id));
    remove_gateway_duplicates(state_dir, &mut local, since_ms, options.until_ms)?;
    rows.extend(local.into_iter().rev().take(limit).map(|call| {
        ListedTurn {
            turn: TurnUsage {
                grant_id: None,
                at_ms: call.at_ms,
                session: call.session,
                session_display: None,
                client: Some(call.agent.client().to_owned()),
                provider_id: String::new(),
                catalog_slug: call.model.clone(),
                upstream_model_id: call.model,
                returned_model: None,
                model_matches: None,
                protocol: String::new(),
                prefix_state: String::new(),
                input_tokens: call.input_tokens,
                cache_read_tokens: call.cache_read_tokens,
                cache_creation_tokens: call.cache_creation_tokens,
                output_tokens: call.output_tokens,
                reasoning_tokens: call.reasoning_tokens,
                reasoning_chars: 0,
                cache_hit_percent: None,
                ttft_ms: None,
                output_tps: None,
                status: TurnStatus::Completed,
                estimated_cost_usd: None,
                error: None,
            }
            .finalize(),
            source: "local_session",
            local_call_id: Some(format!("{}-{:016x}", call.agent.id(), call.id)),
        }
    }));
    rows.sort_by_key(|row| std::cmp::Reverse(row.turn.at_ms));
    rows.truncate(limit);
    Ok(OfflineTurnReport {
        turns: rows,
        unreadable_agents,
    })
}

#[derive(Clone, Copy)]
enum Pairing {
    SameSession,
    NearbyModel,
    FoldedCodexWrite,
}

fn remove_gateway_duplicates(
    state_dir: &Path,
    local: &mut Vec<LocalCall>,
    since_ms: Option<u64>,
    until_ms: Option<u64>,
) -> anyhow::Result<()> {
    let (Some(first), Some(last)) = (local.first(), local.last()) else {
        return Ok(());
    };
    // Query more than the display page so a client filter or shorter page
    // cannot reintroduce a gateway-counted call from a native log. Do not
    // hide a local call if its gateway copy is outside the selected dates.
    let start = first.at_ms.saturating_sub(SAME_SESSION_WINDOW_MS);
    let end = last.at_ms.saturating_add(SAME_SESSION_WINDOW_MS + 1);
    // Share the signature filter with the ledger's candidate index. Repeated
    // native calls with identical counters need only one bucket.
    let mut by_tokens = HashMap::new();
    for call in local.iter() {
        if let Some(key) = signature(
            call.input_tokens,
            call.cache_read_tokens,
            call.cache_creation_tokens,
            call.output_tokens,
        ) {
            by_tokens.entry(key).or_default();
        }
    }
    if by_tokens.is_empty() {
        return Ok(());
    }
    let gateway = read_ledger_turns(
        state_dir,
        &TurnQuery {
            since_ms: Some(since_ms.map_or(start, |since| since.max(start))),
            until_ms: Some(until_ms.map_or(end, |until| until.min(end))),
            limit: MAX_TRACKED_TURNS,
            ..TurnQuery::default()
        },
        Some(&mut by_tokens),
    )?;
    if gateway.is_empty() {
        return Ok(());
    }
    let anonymous = session_tag(ANONYMOUS_SESSION);
    // Exhaust both existing exact-split passes before a folded cache write
    // can consume a gateway reply, even if the folded call is closer.
    for (pairing, window) in [
        (Pairing::SameSession, SAME_SESSION_WINDOW_MS),
        (Pairing::NearbyModel, CLOSE_REPLY_WINDOW_MS),
        (Pairing::FoldedCodexWrite, CLOSE_REPLY_WINDOW_MS),
    ] {
        local.retain(|call| {
            if matches!(pairing, Pairing::FoldedCodexWrite) && call.agent != LocalAgent::Codex {
                return true;
            }
            let Some(candidates) = signature(
                call.input_tokens,
                call.cache_read_tokens,
                call.cache_creation_tokens,
                call.output_tokens,
            )
            .and_then(|key| by_tokens.get_mut(&key)) else {
                return true;
            };
            let at_ms = call.at_ms;
            // The ledger yields newest first; a smaller index also wins ties.
            let end = at_ms.saturating_add(window);
            let offset = candidates.partition_point(|&index| gateway[index].at_ms > end);
            let mut pair = None;
            for (position, &index) in candidates.range(offset..).enumerate() {
                let turn = &gateway[index];
                let distance = at_ms.abs_diff(turn.at_ms);
                // Once timestamps fall below the target, distances can only
                // grow. The window is inclusive; ties keep the newer reply.
                if distance > window {
                    break;
                }
                if let Some((_, best)) = pair
                    && distance >= best
                {
                    if turn.at_ms <= at_ms {
                        break;
                    }
                    continue;
                }
                if can_pair(call, turn, pairing, &anonymous) {
                    pair = Some((offset + position, distance));
                    if turn.at_ms <= at_ms {
                        break;
                    }
                }
            }
            // One gateway reply can replace at most one native call.
            if let Some((position, _)) = pair {
                candidates.remove(position);
                return false;
            }
            true
        });
    }
    Ok(())
}

fn can_pair(local: &LocalCall, gateway: &TurnUsage, pairing: Pairing, anonymous: &str) -> bool {
    // An unattributed gateway row must not remove a native record from its
    // Agent's filtered view, where that gateway row cannot be shown.
    if !gateway
        .client
        .as_deref()
        .is_some_and(|client| local.agent.client().eq_ignore_ascii_case(client))
    {
        return false;
    }
    let same_conversation = gateway.session != anonymous && gateway.session == local.session;
    let same_writes =
        local.cache_creation_tokens.unwrap_or(0) == gateway.cache_creation_tokens.unwrap_or(0);
    let model = local.model.as_str();
    let identities = [
        gateway.catalog_slug.as_str(),
        gateway.upstream_model_id.as_str(),
        gateway.returned_model.as_deref().unwrap_or_default(),
    ];
    match pairing {
        Pairing::SameSession => same_conversation && same_writes,
        Pairing::NearbyModel => {
            same_writes
                && !model.is_empty()
                && identities
                    .into_iter()
                    .any(|other| !other.is_empty() && model_matches(model, other))
        }
        // The weaker token evidence needs an exact model ID. Never strip a
        // namespace or snapshot date here. A reported zero is an explicit split.
        Pairing::FoldedCodexWrite => {
            !same_writes
                && same_conversation
                && local.cache_read_tokens.is_some()
                && local.cache_read_tokens == gateway.cache_read_tokens
                && (local.cache_creation_tokens.is_none()
                    || gateway.cache_creation_tokens.is_none())
                && !model.is_empty()
                && identities.contains(&model)
        }
    }
}
