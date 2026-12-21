//! Deterministic session-scoped redaction and bounded streaming restoration.
//!
//! Each session gets deterministic placeholders via HMAC-SHA256 keyed by the
//! process secret and `session_id`, so repeated turns preserve upstream prompt
//! cache prefixes. Streaming responses pass through a 64-byte lookahead FSM
//! that restores placeholders split across arbitrary SSE chunks without
//! buffering the whole response.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use regex::Regex;
use ring::hmac;
use serde_json::Value;

use super::manifest::{RedactionAction, RedactionRuleSpec};

const SENTINEL_PREFIX: &str = "<<M:";
const SENTINEL_SUFFIX: &str = ">>";
const MAX_LOOKAHEAD_BYTES: usize = 64;
const MAX_SESSION_MAPPINGS: usize = 512;
// At most 16 kind-tag characters fit in the 64-byte lookahead with a 128-bit MAC.
const PLACEHOLDER_MAC_BYTES: usize = 16;

pub(crate) type RedactionRuleId = (String, String);
type ProjectionMatches = HashMap<(usize, String), u64>;

#[derive(Clone, Debug)]
pub struct CompiledRedactionRule {
    pub(crate) owner: String,
    pub id: String,
    pub label: String,
    pub kind_tag: String,
    matches: RuleMatches,
    pub action: RedactionAction,
}

#[derive(Clone, Debug)]
enum RuleMatches {
    Pattern(Regex),
    Detected(HashMap<Arc<str>, Vec<Range<usize>>>),
}

impl CompiledRedactionRule {
    pub fn compile(spec: &RedactionRuleSpec) -> anyhow::Result<Self> {
        Ok(Self {
            owner: String::new(),
            id: spec.id.clone(),
            label: spec.label.clone(),
            kind_tag: spec.kind_tag.to_ascii_uppercase(),
            matches: RuleMatches::Pattern(Regex::new(&spec.pattern)?),
            action: spec.action,
        })
    }

    pub(crate) fn detected(
        owner: String,
        label: String,
        spans: HashMap<Arc<str>, Vec<Range<usize>>>,
    ) -> Self {
        Self {
            owner,
            id: label.to_ascii_lowercase(),
            kind_tag: label.clone(),
            label,
            matches: RuleMatches::Detected(spans),
            action: RedactionAction::MaskReversible,
        }
    }

    fn ranges<'a>(&'a self, text: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
        let (pattern, detected) = match &self.matches {
            RuleMatches::Pattern(pattern) => (Some(pattern), None),
            RuleMatches::Detected(detected) => (None, detected.get(text)),
        };
        pattern
            .into_iter()
            .flat_map(move |pattern| pattern.find_iter(text).map(|matched| matched.range()))
            .chain(detected.into_iter().flatten().cloned())
    }
}

#[derive(Clone, Debug)]
pub struct RedactionSession {
    placeholder_to_original: HashMap<String, (String, usize)>,
    rule_ids: Vec<RedactionRuleId>,
    pub(crate) masked_by_rule: BTreeMap<RedactionRuleId, u64>,
    pub masked_count: usize,
}

impl RedactionSession {
    pub fn is_empty(&self) -> bool {
        self.placeholder_to_original.is_empty()
    }

    pub fn lookup(&self, placeholder: &str) -> Option<&str> {
        self.placeholder_to_original
            .get(placeholder)
            .map(|(text, _)| text.as_str())
    }

    pub(crate) fn placeholder_rule(&self, placeholder: &str) -> Option<&RedactionRuleId> {
        let (_, rule) = self.placeholder_to_original.get(placeholder)?;
        self.rule_ids.get(*rule)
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
    let mut parts = parts.into_iter().peekable();
    let Some(body) = parts.next() else {
        return RedactionOutcome::Unchanged;
    };
    let has_replay = parts.peek().is_some();
    let mut state = SessionAccumulator {
        key: hmac::Key::new(hmac::HMAC_SHA256, hmac_secret),
        session_id,
        rules,
        placeholder_to_original: HashMap::new(),
        matches: ProjectionMatches::new(),
        rejected: None,
    };
    if has_replay && body.is_object() {
        walk_native_projections(body, parts, &mut state);
    } else {
        walk_request_value(body, None, &mut state);
        for part in parts {
            walk_request_value(part, None, &mut state);
        }
    }
    if let Some((rule_id, label)) = state.rejected {
        return RedactionOutcome::Rejected { rule_id, label };
    }
    if state.matches.is_empty() {
        return RedactionOutcome::Unchanged;
    }
    let rule_ids: Vec<_> = rules
        .iter()
        .map(|rule| (rule.owner.clone(), rule.id.clone()))
        .collect();
    let mut masked_by_rule = BTreeMap::<_, u64>::new();
    let mut masked_count = 0usize;
    for ((rule, _), count) in state.matches {
        let total = masked_by_rule.entry(rule_ids[rule].clone()).or_default();
        *total = total.saturating_add(count);
        masked_count = masked_count.saturating_add(count as usize);
    }
    RedactionOutcome::Masked(RedactionSession {
        placeholder_to_original: state.placeholder_to_original,
        rule_ids,
        masked_by_rule,
        masked_count,
    })
}

struct SessionAccumulator<'a> {
    key: hmac::Key,
    session_id: &'a str,
    rules: &'a [CompiledRedactionRule],
    placeholder_to_original: HashMap<String, (String, usize)>,
    matches: ProjectionMatches,
    rejected: Option<(String, String)>,
}

fn walk_native_projections<'a>(
    body: &'a mut Value,
    replay: impl Iterator<Item = &'a mut Value>,
    state: &mut SessionAccumulator<'_>,
) {
    let mut projections = HashMap::<String, ProjectionMatches>::new();
    for (index, part) in std::iter::once(body).chain(replay).enumerate() {
        let Some(fields) = part.as_object_mut() else {
            walk_request_value(part, None, state);
            continue;
        };
        for (name, value) in fields {
            if index == 0
                && name == "input"
                && let Some(items) = value.as_array_mut()
            {
                for item in items {
                    walk_native_item(item, state);
                }
                continue;
            }
            let accumulated = std::mem::take(&mut state.matches);
            walk_request_value(value, Some(name), state);
            // Anthropic system blocks have a second representation as Responses instructions.
            let field = if index != 0 && name == "system" {
                "instructions"
            } else {
                name
            };
            merge_matches(
                projections.entry(field.to_owned()).or_default(),
                std::mem::replace(&mut state.matches, accumulated),
                true,
            );
        }
    }
    for group in projections.into_values() {
        merge_matches(&mut state.matches, group, false);
    }
}

fn walk_native_item(item: &mut Value, state: &mut SessionAccumulator<'_>) {
    let Some(fields) = item.as_object_mut() else {
        walk_request_value(item, None, state);
        return;
    };
    let Some(mut shadow) = fields.remove("__mixin_native_block") else {
        walk_request_value(item, None, state);
        return;
    };
    let mut accumulated = std::mem::take(&mut state.matches);
    walk_request_value(item, None, state);
    let mut canonical = std::mem::take(&mut state.matches);
    walk_request_value(&mut shadow, None, state);
    merge_matches(&mut canonical, std::mem::take(&mut state.matches), true);
    merge_matches(&mut accumulated, canonical, false);
    state.matches = accumulated;
    item["__mixin_native_block"] = shadow;
}

fn merge_matches(into: &mut ProjectionMatches, from: ProjectionMatches, same_field: bool) {
    for (key, count) in from {
        let total = into.entry(key).or_default();
        *total = if same_field {
            (*total).max(count)
        } else {
            total.saturating_add(count)
        };
    }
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

/// Deduplicate canonical input and replay copies before exporting bounded text to a detector.
pub(crate) fn detector_input<'a>(
    parts: impl IntoIterator<Item = &'a Value>,
    max_texts: usize,
    max_bytes: usize,
) -> anyhow::Result<Vec<&'a str>> {
    let mut texts = Vec::new();
    let mut seen = HashSet::new();
    let mut size = 0;
    fn collect<'a>(
        value: &'a Value,
        visit: &mut impl FnMut(&'a str) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        match value {
            Value::String(text) if !text.is_empty() => visit(text)?,
            Value::Array(values) => {
                for value in values {
                    collect(value, visit)?;
                }
            }
            Value::Object(values) => {
                for (key, value) in values {
                    if !should_skip_field(key) {
                        collect(value, visit)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    for part in parts {
        collect(part, &mut |text| {
            if seen.insert(text) {
                size += text.len();
                anyhow::ensure!(
                    size <= max_bytes && texts.len() < max_texts,
                    "privacy model input exceeds configured bounds"
                );
                texts.push(text);
            }
            Ok(())
        })?;
    }
    Ok(texts)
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
    if let Some(rule) = state
        .rules
        .iter()
        .find(|rule| rule.action == RedactionAction::Reject && rule.ranges(input).next().is_some())
    {
        state.rejected = Some((rule.id.clone(), rule.label.clone()));
        return None;
    }
    let mut replacements = BTreeMap::<usize, (usize, String)>::new();
    for (rule_index, rule) in state.rules.iter().enumerate() {
        if rule.action == RedactionAction::Reject {
            continue;
        }
        for matched in rule.ranges(input) {
            if matched.is_empty() {
                continue;
            }
            let last = replacements.range(..matched.end).next_back();
            if let Some((start, (end, _))) = last
                && *end > matched.start
            {
                if *start <= matched.start && *end >= matched.end {
                    continue;
                }
                // A partial overlap cannot be masked safely without leaving part of a match
                // visible or assigning it an incorrect restoration owner.
                state.rejected = Some((rule.id.clone(), rule.label.clone()));
                return None;
            }
            let Some(original) = input.get(matched.clone()) else {
                state.rejected = Some((rule.id.clone(), rule.label.clone()));
                return None;
            };
            let token = deterministic_placeholder(&state.key, state.session_id, rule, original);
            if rule.action == RedactionAction::MaskReversible
                && !remember_mapping(state, rule_index, &token, original)
            {
                return None;
            }
            let count = state
                .matches
                .entry((rule_index, token.clone()))
                .or_default();
            *count = count.saturating_add(1);
            replacements.insert(matched.start, (matched.end, token));
        }
    }
    if replacements.is_empty() {
        return None;
    }
    let mut next = String::with_capacity(input.len());
    let mut last = 0;
    for (start, (end, token)) in replacements {
        next.push_str(&input[last..start]);
        next.push_str(&token);
        last = end;
    }
    next.push_str(&input[last..]);
    Some(next)
}

fn remember_mapping(
    state: &mut SessionAccumulator<'_>,
    rule: usize,
    token: &str,
    original: &str,
) -> bool {
    if let Some((previous, owner)) = state.placeholder_to_original.get(token) {
        if *owner == rule && previous == original {
            return true;
        }
        state.rejected = Some((
            "mapping_conflict".to_owned(),
            "redaction mapping conflict".to_owned(),
        ));
    } else if state.placeholder_to_original.len() == MAX_SESSION_MAPPINGS {
        state.rejected = Some((
            "mapping_limit".to_owned(),
            format!("reversible redaction mapping limit ({MAX_SESSION_MAPPINGS}) exceeded"),
        ));
    } else {
        state
            .placeholder_to_original
            .insert(token.to_owned(), (original.to_owned(), rule));
        return true;
    }
    false
}

fn deterministic_placeholder(
    key: &hmac::Key,
    session_id: &str,
    rule: &CompiledRedactionRule,
    original: &str,
) -> String {
    let mut ctx = hmac::Context::with_key(key);
    ctx.update(session_id.as_bytes());
    ctx.update(b"\0");
    ctx.update(rule.owner.as_bytes());
    ctx.update(b"\0");
    ctx.update(rule.id.as_bytes());
    ctx.update(b"\0");
    ctx.update(rule.kind_tag.as_bytes());
    ctx.update(b"\0");
    ctx.update(if rule.action == RedactionAction::MaskReversible {
        b"reversible\0"
    } else {
        b"irreversible\0"
    });
    ctx.update(original.as_bytes());
    let tag = ctx.sign();
    let mut token = format!("{SENTINEL_PREFIX}{}:", rule.kind_tag);
    use std::fmt::Write as _;
    for byte in &tag.as_ref()[..PLACEHOLDER_MAC_BYTES] {
        let _ = write!(token, "{byte:02x}");
    }
    token.push_str(SENTINEL_SUFFIX);
    token
}

/// Bounded streaming restorer that replaces `<<M:KIND:hex>>` placeholders
/// even when split across multiple SSE delta chunks.
#[derive(Default)]
pub struct StreamRestoreFsm {
    pending: String,
    pub restored_count: usize,
    pub(crate) by_placeholder: HashMap<String, u64>,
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
        let mut cursor = 0;
        loop {
            let remaining = &self.pending[cursor..];
            let Some(start) = remaining.find(SENTINEL_PREFIX) else {
                let keep = if flush_all {
                    0
                } else {
                    trailing_prefix_overlap(remaining, SENTINEL_PREFIX)
                };
                cursor = self.pending.len() - keep;
                out.push_str(&remaining[..remaining.len() - keep]);
                break;
            };
            out.push_str(&remaining[..start]);
            cursor += start;
            let candidate = &remaining[start..];
            let window = &candidate.as_bytes()[..candidate.len().min(MAX_LOOKAHEAD_BYTES)];
            if let Some(end) = window[SENTINEL_PREFIX.len()..]
                .windows(SENTINEL_SUFFIX.len())
                .position(|pair| pair == SENTINEL_SUFFIX.as_bytes())
            {
                let end = end + SENTINEL_PREFIX.len() + SENTINEL_SUFFIX.len();
                let candidate = &candidate[..end];
                if let Some(original) = session.lookup(candidate) {
                    out.push_str(original);
                    self.restored_count = self.restored_count.saturating_add(1);
                    let count = self.by_placeholder.entry(candidate.to_owned()).or_default();
                    *count = count.saturating_add(1);
                    cursor += end;
                } else {
                    // Restart scanning after the prefix: a malformed or fabricated sentinel
                    // cannot consume a real placeholder nested inside it.
                    out.push_str(SENTINEL_PREFIX);
                    cursor += SENTINEL_PREFIX.len();
                }
                continue;
            }
            if flush_all || candidate.len() >= MAX_LOOKAHEAD_BYTES {
                out.push_str(SENTINEL_PREFIX);
                cursor += SENTINEL_PREFIX.len();
                continue;
            }
            break;
        }
        self.pending.drain(..cursor);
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
