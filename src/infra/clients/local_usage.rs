//! Read-only projections of native Agent logs. Only metering fields are
//! deserialized; message bodies, tool data and account state are not retained.

use std::collections::HashMap;
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use serde::Deserialize;
use walkdir::WalkDir;

use crate::usage::{TurnStatus, TurnUsage, session_tag};

// A tool result can occupy an entire JSONL line. Skip exceptionally large
// records rather than allocating in proportion to arbitrary log contents.
const MAX_LINE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_MODEL_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LocalAgent {
    Agy,
    Claude,
    Codex,
}

impl LocalAgent {
    pub(crate) const ALL: [Self; 3] = [Self::Agy, Self::Claude, Self::Codex];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub(crate) fn client(self) -> &'static str {
        match self {
            Self::Agy => "agy",       // Existing gateway framework ID.
            Self::Claude => "Claude", // Existing gateway attribution label.
            Self::Codex => "Codex",
        }
    }

    pub(crate) fn from_label(label: &str) -> Option<Self> {
        for (alias, agent) in [
            ("Claude Code", Self::Claude),
            ("Antigravity CLI", Self::Agy),
        ] {
            if label.eq_ignore_ascii_case(alias) {
                return Some(agent);
            }
        }
        Self::ALL.into_iter().find(|agent| {
            agent.id().eq_ignore_ascii_case(label) || agent.client().eq_ignore_ascii_case(label)
        })
    }

    fn roots(self, home: &Path) -> Vec<(PathBuf, usize)> {
        match self {
            Self::Agy => vec![(home.join(".gemini/antigravity-cli/brain"), 4)],
            Self::Claude => {
                let home = std::env::var_os("CLAUDE_CONFIG_DIR")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".claude"));
                // Project/session/subagents/workflows/run/agent.jsonl.
                vec![(home.join("projects"), 6)]
            }
            Self::Codex => {
                let home = std::env::var_os("CODEX_HOME")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".codex"));
                vec![
                    (home.join("sessions"), 4), // year/month/day/rollout.jsonl
                    (home.join("archived_sessions"), 1),
                ]
            }
        }
    }
}

pub(crate) struct LocalCall {
    pub(crate) id: String,
    pub(crate) turn: TurnUsage,
}

#[derive(Default)]
pub(crate) struct LocalUsageRead {
    pub(crate) calls: Vec<LocalCall>,
    pub(crate) incomplete: bool,
}

pub(crate) fn read_calls(
    agent: LocalAgent,
    home: &Path,
    since_ms: u64,
    until_ms: Option<u64>,
) -> LocalUsageRead {
    let mut calls = HashMap::<String, LocalCall>::new();
    let mut incomplete = false;
    let since = UNIX_EPOCH.checked_add(Duration::from_millis(since_ms));
    for (root, depth) in agent.roots(home) {
        let entries = WalkDir::new(&root)
            .follow_root_links(false)
            .min_depth(1)
            .max_depth(depth)
            .into_iter()
            .filter_entry(|entry| {
                agent != LocalAgent::Agy
                    || match entry.depth() {
                        2 => entry.file_name() == ".system_generated",
                        3 => entry.file_name() == "logs",
                        4 => entry.file_name() == "transcript_full.jsonl",
                        _ => true,
                    }
            });
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    incomplete |= !error.io_error().is_some_and(was_removed);
                    continue;
                }
            };
            let path = entry.path();
            if !entry.file_type().is_file()
                || path.extension().is_none_or(|ext| ext != "jsonl")
                || (agent == LocalAgent::Codex
                    && !entry.file_name().to_string_lossy().starts_with("rollout-"))
            {
                continue;
            }
            match entry.metadata().map(|metadata| metadata.modified().ok()) {
                Ok(Some(modified)) if since.is_some_and(|since| modified < since) => continue,
                Ok(_) => {}
                Err(error) => {
                    incomplete |= !error.io_error().is_some_and(was_removed);
                    continue;
                }
            }
            let mut rollout = CodexRollout::default();
            let result = visit_lines(path, |line| {
                let call = match agent {
                    LocalAgent::Agy => agy_call(path, line),
                    LocalAgent::Claude => claude_call(line),
                    LocalAgent::Codex => rollout.call(line),
                };
                if let Some(call) = call
                    && call.turn.at_ms >= since_ms
                    && until_ms.is_none_or(|end| call.turn.at_ms < end)
                {
                    calls
                        .entry(call.id.clone())
                        .and_modify(|existing| {
                            // Claude logs multiple blocks with one message ID.
                            // Keep the best meter and the first timestamp.
                            let at_ms = existing.turn.at_ms.min(call.turn.at_ms);
                            if call.turn.output_tokens > existing.turn.output_tokens {
                                existing.turn = call.turn.clone();
                            }
                            existing.turn.at_ms = at_ms;
                        })
                        .or_insert(call);
                }
            });
            if let Err(error) = result
                && !was_removed(&error)
            {
                incomplete = true;
            }
        }
    }
    LocalUsageRead {
        calls: calls.into_values().collect(),
        incomplete,
    }
}

fn was_removed(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

fn visit_lines(path: &Path, mut visit: impl FnMut(&[u8])) -> io::Result<()> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut reader)
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.len() as u64 <= MAX_LINE_BYTES {
            visit(&line);
        } else if line.last() != Some(&b'\n') {
            reader.skip_until(b'\n')?;
        }
    }
}

#[derive(Deserialize)]
struct PromptUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    #[serde(alias = "cached_input_tokens", alias = "cache_read_input_tokens")]
    cache_read_tokens: Option<u64>,
    #[serde(
        alias = "cache_write_input_tokens",
        alias = "cache_creation_input_tokens"
    )]
    cache_creation_tokens: Option<u64>,
    reasoning_output_tokens: Option<u64>,
}

impl PromptUsage {
    fn into_call(
        self,
        agent: LocalAgent,
        session: &str,
        id: impl Hash,
        timestamp: &str,
        model: Option<&str>,
    ) -> Option<LocalCall> {
        // Some agents write status-only steps and synthetic all-zero usage.
        let tokens = [
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_creation_tokens,
        ];
        if !tokens.into_iter().flatten().any(|tokens| tokens > 0) {
            return None;
        }
        let at_ms = chrono::DateTime::parse_from_rfc3339(timestamp)
            .ok()?
            .timestamp_millis()
            .try_into()
            .ok()?;
        let model = model
            .map(str::trim)
            .filter(|model| model.len() <= MAX_MODEL_BYTES && !model.chars().any(char::is_control))
            .unwrap_or_default();
        let mut hash = DefaultHasher::new();
        id.hash(&mut hash);
        Some(LocalCall {
            id: format!("{}-{:016x}", agent.id(), hash.finish()),
            turn: TurnUsage {
                at_ms,
                session: session_tag(session),
                session_display: None,
                client: Some(agent.client().to_owned()),
                provider_id: String::new(),
                catalog_slug: model.to_owned(),
                upstream_model_id: model.to_owned(),
                returned_model: None,
                model_matches: None,
                protocol: String::new(),
                prefix_state: String::new(),
                input_tokens: self.input_tokens,
                cache_read_tokens: self.cache_read_tokens,
                cache_creation_tokens: self.cache_creation_tokens,
                output_tokens: self.output_tokens,
                reasoning_tokens: self.reasoning_output_tokens,
                reasoning_chars: 0,
                cache_hit_percent: None,
                ttft_ms: None,
                output_tps: None,
                status: TurnStatus::Completed,
                estimated_cost_usd: None,
                error: None,
            }
            .finalize(),
        })
    }
}

#[derive(Deserialize)]
struct AgyStep<'a> {
    source: &'a str,
    status: &'a str,
    step_index: u64,
    created_at: &'a str,
    model: Option<&'a str>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

fn agy_call(path: &Path, line: &[u8]) -> Option<LocalCall> {
    let step: AgyStep<'_> = serde_json::from_slice(line).ok()?;
    if step.source != "MODEL" || step.status != "DONE" {
        return None;
    }
    let session = path.ancestors().nth(3)?.file_name()?.to_str()?;
    PromptUsage {
        input_tokens: step.input_tokens,
        cache_read_tokens: step.cache_read_tokens,
        cache_creation_tokens: None,
        output_tokens: step.output_tokens,
        reasoning_output_tokens: None,
    }
    .into_call(
        LocalAgent::Agy,
        session,
        (session, step.step_index),
        step.created_at,
        step.model,
    )
}

#[derive(Deserialize)]
struct ClaudeMessage<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    timestamp: &'a str,
    #[serde(rename = "sessionId")]
    session: &'a str,
    #[serde(borrow)]
    message: ClaudeAssistant<'a>,
}

#[derive(Deserialize)]
struct ClaudeAssistant<'a> {
    id: &'a str,
    model: &'a str,
    usage: PromptUsage,
}

fn claude_call(line: &[u8]) -> Option<LocalCall> {
    let message: ClaudeMessage<'_> = serde_json::from_slice(line).ok()?;
    if message.kind != "assistant" || message.message.model == "<synthetic>" {
        return None;
    }
    message.message.usage.into_call(
        LocalAgent::Claude,
        message.session,
        message.message.id,
        message.timestamp,
        Some(message.message.model),
    )
}

#[derive(Default)]
struct CodexRollout {
    session: String,
    model: Option<String>,
    last_total: Option<u64>,
    line: usize,
}

#[derive(Deserialize)]
struct CodexEvent<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    timestamp: &'a str,
    #[serde(borrow)]
    payload: &'a serde_json::value::RawValue,
}

#[derive(Deserialize)]
struct CodexSession {
    id: String,
}

#[derive(Deserialize)]
struct CodexContext {
    model: String,
}

#[derive(Deserialize)]
struct CodexEventMsg<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    info: Option<CodexTokenCount>,
}

#[derive(Deserialize)]
struct CodexUsageRecord<'a> {
    response_id: Option<&'a str>,
    session_id: Option<&'a str>,
    model: Option<&'a str>,
    thread_token_usage: CodexTotal,
    usage: PromptUsage,
}

#[derive(Deserialize)]
struct CodexTokenCount {
    total_token_usage: CodexTotal,
    last_token_usage: PromptUsage,
}

#[derive(Deserialize)]
struct CodexTotal {
    total_tokens: u64,
}

impl CodexRollout {
    fn call(&mut self, line: &[u8]) -> Option<LocalCall> {
        self.line += 1;
        // Most rollout bytes are tool outputs, not metering events. Test the
        // small set of event names before validating the JSON.
        if ![
            b"\"session_meta\"".as_slice(),
            b"\"turn_context\"",
            b"\"token_count\"",
            b"\"token_usage_record\"",
        ]
        .into_iter()
        .any(|kind| memchr::memmem::find(line, kind).is_some())
        {
            return None;
        }
        let record: CodexEvent<'_> = serde_json::from_slice(line).ok()?;
        let payload = record.payload.get();
        let (session, model, response, total, mut usage) = match record.kind {
            "token_usage_record" => {
                let meter: CodexUsageRecord<'_> = serde_json::from_str(payload).ok()?;
                (
                    meter.session_id.unwrap_or(&self.session),
                    meter.model.or(self.model.as_deref()),
                    meter.response_id,
                    meter.thread_token_usage.total_tokens,
                    meter.usage,
                )
            }
            "event_msg" => {
                let event: CodexEventMsg<'_> = serde_json::from_str(payload).ok()?;
                if event.kind != "token_count" {
                    return None;
                }
                let count = event.info?;
                (
                    self.session.as_str(),
                    self.model.as_deref(),
                    None,
                    count.total_token_usage.total_tokens,
                    count.last_token_usage,
                )
            }
            "session_meta" => {
                let session = serde_json::from_str::<CodexSession>(payload).ok()?.id;
                if self.session != session {
                    self.last_total = None;
                    self.session = session;
                }
                return None;
            }
            "turn_context" => {
                self.model = Some(serde_json::from_str::<CodexContext>(payload).ok()?.model);
                return None;
            }
            _ => return None,
        };
        // Current Codex writes a response record and then a compatibility
        // token_count event at the same cumulative total. Older rollouts
        // have only token_count, which can itself repeat on a rate update.
        if session.is_empty() || self.last_total.replace(total) == Some(total) {
            return None;
        }
        // Codex includes cache reads and writes in input; the ledger
        // records each input category separately.
        usage.input_tokens = usage.input_tokens.map(|input| {
            input
                .saturating_sub(usage.cache_read_tokens.unwrap_or(0))
                .saturating_sub(usage.cache_creation_tokens.unwrap_or(0))
        });
        usage.into_call(
            LocalAgent::Codex,
            session,
            (response, response.is_none().then_some((session, self.line))),
            record.timestamp,
            model,
        )
    }
}
