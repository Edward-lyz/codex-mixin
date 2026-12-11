//! Offline request lists for the CLI and desktop. Local calls are never
//! imported into the gateway ledger, aggregates, or HTTP usage endpoints.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::ensure;
use serde::Serialize;

use crate::clients::local_usage::{LocalAgent, LocalCall, read_calls};
use crate::usage::{
    ANONYMOUS_SESSION, DEFAULT_TURN_LIMIT, MAX_TRACKED_TURNS, MAX_TURN_PAGE, TurnQuery, TurnStatus,
    TurnUsage, first_day_start_ms, model_matches, read_ledger_turns, session_tag,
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
                (1..=3_650).contains(&days),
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
    local.sort_unstable_by(|a, b| (a.turn.at_ms, &a.id).cmp(&(b.turn.at_ms, &b.id)));
    remove_gateway_duplicates(state_dir, &mut local, since_ms, options.until_ms)?;
    rows.extend(local.into_iter().rev().map(|call| ListedTurn {
        turn: call.turn,
        source: "local_session",
        local_call_id: Some(call.id),
    }));
    rows.sort_by_key(|row| std::cmp::Reverse(row.turn.at_ms));
    rows.truncate(limit);
    Ok(OfflineTurnReport {
        turns: rows,
        unreadable_agents,
    })
}

// Complete, exact token splits are a prerequisite for matching. In particular,
// a native event with missing input/output must not mask a metered reply.
fn signature(turn: &TurnUsage) -> Option<[u64; 4]> {
    Some([
        turn.input_tokens?,
        turn.cache_read_tokens.unwrap_or(0),
        turn.cache_creation_tokens.unwrap_or(0),
        turn.output_tokens?,
    ])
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
    let start = first.turn.at_ms.saturating_sub(SAME_SESSION_WINDOW_MS);
    let end = last.turn.at_ms.saturating_add(SAME_SESSION_WINDOW_MS + 1);
    let gateway = read_ledger_turns(
        state_dir,
        &TurnQuery {
            since_ms: Some(since_ms.map_or(start, |since| since.max(start))),
            until_ms: Some(until_ms.map_or(end, |until| until.min(end))),
            limit: MAX_TRACKED_TURNS,
            ..TurnQuery::default()
        },
    )?;
    let mut by_tokens = HashMap::<_, Vec<_>>::new();
    for (index, turn) in gateway.iter().enumerate().rev() {
        if let (TurnStatus::Completed, Some(key)) = (turn.status, signature(turn)) {
            by_tokens.entry(key).or_default().push((index, turn));
        }
    }
    let anonymous = session_tag(ANONYMOUS_SESSION);
    let mut matched = HashSet::new();
    // Match by session first, before an unrelated conversation with the same
    // counters could consume a gateway reply via the closer-time heuristic.
    for same_session in [true, false] {
        let window = if same_session {
            SAME_SESSION_WINDOW_MS
        } else {
            CLOSE_REPLY_WINDOW_MS
        };
        local.retain(|call| {
            let Some(candidates) = signature(&call.turn).and_then(|key| by_tokens.get(&key)) else {
                return true;
            };
            let at_ms = call.turn.at_ms;
            let start = at_ms.saturating_sub(window);
            let offset = candidates.partition_point(|(_, turn)| turn.at_ms < start);
            let pair = candidates[offset..]
                .iter()
                .take_while(|(_, turn)| turn.at_ms <= at_ms.saturating_add(window))
                .filter(|(index, _)| !matched.contains(index))
                .filter(|(_, turn)| can_pair(&call.turn, turn, same_session, &anonymous))
                .map(|(index, turn)| (at_ms.abs_diff(turn.at_ms), *index))
                .min();
            // One gateway reply can replace at most one native call.
            pair.is_none_or(|(_, index)| !matched.insert(index))
        });
    }
    Ok(())
}

fn can_pair(local: &TurnUsage, gateway: &TurnUsage, same_session: bool, anonymous: &str) -> bool {
    // An unattributed gateway row must not remove a native record from its
    // Agent's filtered view, where that gateway row cannot be shown.
    if !local
        .client
        .as_deref()
        .zip(gateway.client.as_deref())
        .is_some_and(|(local, gateway)| local.eq_ignore_ascii_case(gateway))
    {
        return false;
    }
    if same_session {
        return gateway.session != anonymous && gateway.session == local.session;
    }
    let model = &local.upstream_model_id;
    !model.is_empty()
        && [
            gateway.catalog_slug.as_str(),
            gateway.upstream_model_id.as_str(),
            gateway.returned_model.as_deref().unwrap_or_default(),
        ]
        .into_iter()
        .any(|other| !other.is_empty() && model_matches(model, other))
}
