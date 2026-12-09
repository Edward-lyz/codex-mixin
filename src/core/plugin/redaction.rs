//! Deterministic session-scoped redaction and bounded streaming restoration.
//!
//! Each session gets deterministic placeholders via HMAC-SHA256 keyed by the
//! process secret and `session_id`, so repeated turns preserve upstream prompt
//! cache prefixes. Streaming responses pass through a 64-byte lookahead FSM
//! that restores placeholders split across arbitrary SSE chunks without
//! buffering the whole response.

use std::collections::HashMap;

use regex::Regex;
use ring::hmac;
use serde_json::Value;

use super::manifest::{RedactionAction, RedactionRuleSpec};

const SENTINEL_PREFIX: &str = "<<M:";
const SENTINEL_SUFFIX: &str = ">>";
const MAX_LOOKAHEAD_BYTES: usize = 64;
const MAX_SESSION_MAPPINGS: usize = 512;

#[derive(Clone, Debug)]
pub struct CompiledRedactionRule {
    pub id: String,
    pub label: String,
    pub kind_tag: String,
    pub regex: Regex,
    pub action: RedactionAction,
}

impl CompiledRedactionRule {
    pub fn compile(spec: &RedactionRuleSpec) -> anyhow::Result<Self> {
        Ok(Self {
            id: spec.id.clone(),
            label: spec.label.clone(),
            kind_tag: spec.kind_tag.to_ascii_uppercase(),
            regex: Regex::new(&spec.pattern)?,
            action: spec.action,
        })
    }
}

#[derive(Clone, Debug)]
pub struct RedactionSession {
    placeholder_to_original: HashMap<String, String>,
    pub masked_count: usize,
}

impl RedactionSession {
    pub fn is_empty(&self) -> bool {
        self.placeholder_to_original.is_empty()
    }

    pub fn lookup(&self, placeholder: &str) -> Option<&str> {
        self.placeholder_to_original
            .get(placeholder)
            .map(String::as_str)
    }
}

#[derive(Debug)]
pub enum RedactionOutcome {
    Unchanged,
    Masked(RedactionSession),
    Rejected { rule_id: String, label: String },
}

/// Apply all compiled redaction rules recursively to user-facing string fields
/// in a normalized Responses API request body while preserving JSON structure
/// and tool call identifiers.
pub fn redact_request_body(
    body: &mut Value,
    rules: &[CompiledRedactionRule],
    hmac_secret: &[u8],
    session_id: &str,
) -> RedactionOutcome {
    redact_request_parts(std::iter::once(body), rules, hmac_secret, session_id)
}
/// Redact wire-replay metadata and the canonical input in the same restoration session.
pub fn redact_request_parts<'a>(
    parts: impl IntoIterator<Item = &'a mut Value>,
    rules: &[CompiledRedactionRule],
    hmac_secret: &[u8],
    session_id: &str,
) -> RedactionOutcome {
    if rules.is_empty() {
        return RedactionOutcome::Unchanged;
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, hmac_secret);
    let mut state = SessionAccumulator {
        key,
        session_id,
        rules,
        placeholder_to_original: HashMap::new(),
        masked_count: 0,
        rejected: None,
    };
    for part in parts {
        walk_request_value(part, None, &mut state);
    }
    if let Some((rule_id, label)) = state.rejected {
        return RedactionOutcome::Rejected { rule_id, label };
    }
    if state.masked_count == 0 {
        return RedactionOutcome::Unchanged;
    }
    RedactionOutcome::Masked(RedactionSession {
        placeholder_to_original: state.placeholder_to_original,
        masked_count: state.masked_count,
    })
}

struct SessionAccumulator<'a> {
    key: hmac::Key,
    session_id: &'a str,
    rules: &'a [CompiledRedactionRule],
    placeholder_to_original: HashMap<String, String>,
    masked_count: usize,
    rejected: Option<(String, String)>,
}

fn should_skip_field(field_name: &str) -> bool {
    matches!(
        field_name,
        "model"
            | "type"
            | "role"
            | "id"
            | "call_id"
            | "tool_call_id"
            | "name"
            | "status"
            | "effort"
            | "format"
            | "encrypted_content"
    )
}

fn walk_request_value(
    value: &mut Value,
    key_name: Option<&str>,
    state: &mut SessionAccumulator<'_>,
) {
    if state.rejected.is_some() {
        return;
    }
    if let Some(name) = key_name
        && should_skip_field(name)
    {
        return;
    }
    match value {
        Value::String(text) => {
            if let Some(replaced) = redact_text(text, state) {
                *text = replaced;
            }
        }
        Value::Array(items) => {
            for item in items {
                walk_request_value(item, None, state);
                if state.rejected.is_some() {
                    return;
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                walk_request_value(v, Some(k.as_str()), state);
                if state.rejected.is_some() {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn redact_text(input: &str, state: &mut SessionAccumulator<'_>) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    let mut current = input.to_owned();
    let mut changed = false;
    for rule in state.rules {
        if !rule.regex.is_match(&current) {
            continue;
        }
        if rule.action == RedactionAction::Reject {
            state.rejected = Some((rule.id.clone(), rule.label.clone()));
            return None;
        }
        let mut next = String::with_capacity(current.len());
        let mut last = 0usize;
        for matched in rule.regex.find_iter(&current) {
            let original = matched.as_str();
            if original.starts_with(SENTINEL_PREFIX) && original.ends_with(SENTINEL_SUFFIX) {
                continue;
            }
            next.push_str(&current[last..matched.start()]);
            let token =
                deterministic_placeholder(&state.key, state.session_id, &rule.kind_tag, original);
            if rule.action == RedactionAction::MaskReversible {
                if !state.placeholder_to_original.contains_key(&token)
                    && state.placeholder_to_original.len() >= MAX_SESSION_MAPPINGS
                {
                    state.rejected = Some((
                        "mapping_limit".to_owned(),
                        format!(
                            "reversible redaction mapping limit ({MAX_SESSION_MAPPINGS}) exceeded"
                        ),
                    ));
                    return None;
                }
                state
                    .placeholder_to_original
                    .entry(token.clone())
                    .or_insert_with(|| original.to_owned());
            }
            next.push_str(&token);
            last = matched.end();
            state.masked_count = state.masked_count.saturating_add(1);
            changed = true;
        }
        if last > 0 {
            next.push_str(&current[last..]);
            current = next;
        }
    }
    changed.then_some(current)
}

fn deterministic_placeholder(
    key: &hmac::Key,
    session_id: &str,
    kind_tag: &str,
    original: &str,
) -> String {
    let mut ctx = hmac::Context::with_key(key);
    ctx.update(session_id.as_bytes());
    ctx.update(b"\0");
    ctx.update(kind_tag.as_bytes());
    ctx.update(b"\0");
    ctx.update(original.as_bytes());
    let tag = ctx.sign();
    let bytes = tag.as_ref();
    format!(
        "{SENTINEL_PREFIX}{kind_tag}:{:02x}{:02x}{:02x}{:02x}{SENTINEL_SUFFIX}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

/// Bounded streaming restorer that replaces `<<M:KIND:xxxxxxxx>>` placeholders
/// even when split across multiple SSE delta chunks.
#[derive(Default)]
pub struct StreamRestoreFsm {
    pending: String,
    pub restored_count: usize,
}

impl StreamRestoreFsm {
    pub fn push(&mut self, chunk: &str, session: &RedactionSession) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        self.pending.push_str(chunk);
        self.drain(session, false)
    }

    pub fn finish(&mut self, session: &RedactionSession) -> String {
        self.drain(session, true)
    }

    fn drain(&mut self, session: &RedactionSession, flush_all: bool) -> String {
        let mut out = String::with_capacity(self.pending.len());
        loop {
            let Some(start) = self.pending.find(SENTINEL_PREFIX) else {
                if flush_all {
                    out.push_str(&self.pending);
                    self.pending.clear();
                } else {
                    let keep = trailing_prefix_overlap(&self.pending, SENTINEL_PREFIX);
                    let emit_len = self.pending.len().saturating_sub(keep);
                    if emit_len > 0 {
                        out.push_str(&self.pending[..emit_len]);
                        self.pending.drain(..emit_len);
                    }
                }
                break;
            };
            if start > 0 {
                out.push_str(&self.pending[..start]);
                self.pending.drain(..start);
            }
            if let Some(end_rel) = self.pending[SENTINEL_PREFIX.len()..].find(SENTINEL_SUFFIX) {
                let end = SENTINEL_PREFIX.len() + end_rel + SENTINEL_SUFFIX.len();
                let candidate = &self.pending[..end];
                if let Some(original) = session.lookup(candidate) {
                    out.push_str(original);
                    self.restored_count = self.restored_count.saturating_add(1);
                } else {
                    out.push_str(candidate);
                }
                self.pending.drain(..end);
                continue;
            }
            if flush_all || self.pending.len() >= MAX_LOOKAHEAD_BYTES {
                out.push_str(&self.pending[..SENTINEL_PREFIX.len()]);
                self.pending.drain(..SENTINEL_PREFIX.len());
                continue;
            }
            break;
        }
        out
    }
}

fn trailing_prefix_overlap(text: &str, prefix: &str) -> usize {
    let max_len = (prefix.len().saturating_sub(1)).min(text.len());
    for len in (1..=max_len).rev() {
        if text.is_char_boundary(text.len() - len) && text.ends_with(&prefix[..len]) {
            return len;
        }
    }
    0
}

/// Bounded streaming filter that strips `<think>...</think>` blocks from text
/// deltas without buffering full responses.
#[derive(Default)]
pub struct ThinkTagStripper {
    in_think: bool,
    pending: String,
}

const OPEN_THINK: &str = "<think>";
const CLOSE_THINK: &str = "</think>";

impl ThinkTagStripper {
    pub fn push(&mut self, chunk: &str) -> String {
        self.pending.push_str(chunk);
        self.drain(false)
    }

    pub fn finish(&mut self) -> String {
        self.drain(true)
    }

    fn drain(&mut self, flush_all: bool) -> String {
        let mut out = String::new();
        loop {
            if self.in_think {
                if let Some(pos) = self.pending.find(CLOSE_THINK) {
                    self.pending.drain(..pos + CLOSE_THINK.len());
                    self.in_think = false;
                    continue;
                }
                if flush_all {
                    self.pending.clear();
                } else {
                    let keep = trailing_prefix_overlap(&self.pending, CLOSE_THINK);
                    let drop_len = self.pending.len().saturating_sub(keep);
                    if drop_len > 0 {
                        self.pending.drain(..drop_len);
                    }
                }
                break;
            }
            if let Some(pos) = self.pending.find(OPEN_THINK) {
                out.push_str(&self.pending[..pos]);
                self.pending.drain(..pos + OPEN_THINK.len());
                self.in_think = true;
                continue;
            }
            if flush_all {
                out.push_str(&self.pending);
                self.pending.clear();
            } else {
                let keep = trailing_prefix_overlap(&self.pending, OPEN_THINK);
                let emit_len = self.pending.len().saturating_sub(keep);
                if emit_len > 0 {
                    out.push_str(&self.pending[..emit_len]);
                    self.pending.drain(..emit_len);
                }
            }
            break;
        }
        out
    }
}
