//! Compatibility for a client-advertised Codex CUA completion directive.
//! This projects an existing assistant message; it never executes a tool,
//! requests another sample, or proves that the browser action succeeded.
use super::state::{AssistantMessagePhase, MapperState};
use super::*;

const CUA_NAMESPACE: &str = "mcp__cua_repl";
const CUA_FUNCTION: &str = "js";
const MARKER_PREFIX: &str = "::browser-complete{title=\"";
const MAX_MARKER_BYTES: usize = 1024;
// Match the two positive, independent parts of the published direct CUA
// tool convention (https://getvalo.dev/guide/codex-direct-tools,
// corroborated by lbjlaq/Antigravity-Manager#4130). These are protocol shape
// evidence, not authorization to perform anything described by the tool.
const COMPLETION_RULE: &str = concat!(
    "Completion is a standalone assistant commentary message containing only ",
    "`::browser-complete{title=\"<headline>\"}`. Never put it in a tool call or final reply."
);
// The public paragraph may carry this exact title-only clarification.
const TITLE_RULE: &str = concat!(
    " Use 3\u{2013}6 words starting with a past-tense verb to describe the observed outcome.",
    " Omit identifiers."
);
const CONTINUE_CASE: &str = "A non-CUA tool, final reply, or chat question";
const CONTINUE_RULE: &str =
    "Finish required tab marking, emit completion, then take that action in the same response.";
const MAX_DECLARATION_BYTES: usize = 1024;

/// Only an explicitly declared convention and a matching tool result in the
/// current turn authorize interpreting a reserved assistant prefix. Tool
/// result text and client arguments don't establish the convention.
pub(crate) fn browser_completion_convention(request: &Value, active: &ToolNameMap) -> bool {
    // The converter's name map is limited to the tools actually sent for
    // this request, after defer_loading and tool_choice/allowed_tools. The
    // declaration must also be a current direct declaration, not a catalog
    // entry recovered from a tool_search result or an old turn.
    if active
        .upstream_name_for_codex(Some(CUA_NAMESPACE), CUA_FUNCTION)
        .is_none()
    {
        return false;
    }
    let Ok(tools) = crate::protocol::convert::current_tool_declarations(request) else {
        return false;
    };
    let advertised = tools.iter().any(|namespace| {
        namespace["type"] == "namespace"
            && namespace["name"] == CUA_NAMESPACE
            && namespace["defer_loading"] != true
            && namespace["tools"].as_array().is_some_and(|nested| {
                nested.iter().any(|tool| {
                    tool["type"] == "function"
                        && tool["name"] == CUA_FUNCTION
                        && tool["defer_loading"] != true
                        && tool["description"].as_str().is_some_and(declares_marker)
                })
            })
    });
    if !advertised {
        return false;
    }
    let Some(input) = request["input"].as_array() else {
        return false;
    };
    let Some(turn_start) = input.iter().rposition(|item| {
        item["role"] == "user" && (item.get("type").is_none() || item["type"] == "message")
    }) else {
        return false;
    };
    // A final answer after the tool result belongs to a closed turn. Do not
    // reuse its tool evidence for a later sample.
    let turn = &input[turn_start + 1..];
    let mut calls = HashSet::new();
    let mut paired = false;
    let mut seen = HashSet::new();
    let mut browser_ids = HashSet::new();
    for item in turn {
        match item["type"].as_str() {
            None | Some("message")
                if item["role"] == "assistant" && item["phase"] == "final_answer" =>
            {
                calls.clear();
                paired = false;
            }
            Some("function_call") => {
                let Some(id) = item["call_id"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                if !seen.insert(id) {
                    return false;
                }
                if item["namespace"] == CUA_NAMESPACE
                    && item["name"] == CUA_FUNCTION
                    && (item.get("status").is_none() || item["status"] == "completed")
                    && item["arguments"].as_str().is_some_and(|args| {
                        serde_json::from_str::<Value>(args).is_ok_and(|args| {
                            args["code"]
                                .as_str()
                                .is_some_and(|code| !code.trim().is_empty())
                        })
                    })
                {
                    calls.insert(id);
                    browser_ids.insert(id);
                }
            }
            Some("function_call_output") => {
                let Some(id) = item["call_id"].as_str() else {
                    continue;
                };
                if !calls.remove(id) {
                    // Duplicate/unmatched output for a previously seen CUA
                    // call is not valid evidence of a new tool result.
                    if browser_ids.contains(id) {
                        return false;
                    }
                    continue;
                }
                paired |= (item.get("status").is_none() || item["status"] == "completed")
                    && valid_output(&item["output"]);
            }
            _ => {}
        }
    }
    paired && calls.is_empty()
}

fn valid_output(output: &Value) -> bool {
    if let Some(text) = output.as_str() {
        return !text.trim().is_empty();
    }
    output.as_array().is_some_and(|items| {
        let mut meaningful = false;
        items.iter().all(|item| {
            let content = match item["type"].as_str() {
                Some("input_text") => item["text"].as_str(),
                Some("input_image") => item["image_url"].as_str(),
                _ => None,
            };
            if let Some(content) = content {
                meaningful |= !content.trim().is_empty();
                true
            } else {
                false
            }
        }) && meaningful
    })
}

fn declares_marker(description: &str) -> bool {
    let mut completion = false;
    let mut continuation = false;
    let mut literals = DescriptionLiterals::default();
    let mut paragraph = String::new();
    let mut paragraph_start = true;

    for raw in description.lines() {
        let line = raw.trim();
        let literal = literals.skip_line(raw, line);
        if literal || line.is_empty() || line.contains('|') {
            completion |= completion_paragraph(&paragraph);
            paragraph.clear();
            paragraph_start = true;
            // Only top-level, unquoted declaration rows opt in. A nested
            // Markdown list/example must not acquire control semantics.
            if !literal && !raw.starts_with(char::is_whitespace) {
                continuation |= continuation_row(line);
            }
            continue;
        }

        let top_level_start = paragraph_start && !raw.starts_with(char::is_whitespace);
        append_rule_line(&mut paragraph, top_level_start, line);
        paragraph_start = false;
    }
    completion |= completion_paragraph(&paragraph);
    completion && continuation
}

// We recognize only independent positive, top-level Markdown structures.
// Treat ambiguous literal/quoted content conservatively rather than attempting
// to interpret the natural language in a quoted example.
#[derive(Default)]
struct DescriptionLiterals {
    fence: Option<(u8, usize)>,
    html_end: Option<&'static str>,
    quoted_paragraph: bool,
}

impl DescriptionLiterals {
    fn skip_line(&mut self, raw: &str, line: &str) -> bool {
        if self.html_end.is_some() {
            return html_literal_line(line, &mut self.html_end);
        }
        if self.fence.is_some() {
            fence_boundary(raw, &mut self.fence);
            return true;
        }
        if line.is_empty() {
            self.quoted_paragraph = false;
            return false;
        }
        if line.starts_with('>') || raw.starts_with("    ") || raw.starts_with('\t') {
            // Markdown permits a quote's lazy continuation without >.
            // Do not treat such lines as an independent declaration.
            self.quoted_paragraph = true;
        }
        if self.quoted_paragraph {
            return true;
        }
        fence_boundary(raw, &mut self.fence) || html_literal_line(line, &mut self.html_end)
    }
}

// CommonMark fenced blocks: at most three leading spaces, same delimiter
// character, a closing run at least as long as the opening run, and no
// non-whitespace after the closing run.
fn fence_boundary(raw: &str, fence: &mut Option<(u8, usize)>) -> bool {
    let line = raw.trim_start_matches(' ');
    if raw.len() - line.len() > 3 {
        return false;
    }
    let Some(marker @ (b'`' | b'~')) = line.as_bytes().first().copied() else {
        return false;
    };
    let length = line.bytes().take_while(|byte| *byte == marker).count();
    if length < 3 {
        return false;
    }
    let tail = &line[length..];
    if let Some((opening, minimum)) = *fence {
        if marker == opening
            && length >= minimum
            && tail.bytes().all(|byte| matches!(byte, b' ' | b'\t'))
        {
            *fence = None;
            return true;
        }
        return false;
    }
    // Backtick runs in an opening info string are not valid fences.
    if marker == b'`' && tail.contains('`') {
        return false;
    }
    *fence = Some((marker, length));
    true
}

fn html_literal_line(line: &str, end: &mut Option<&'static str>) -> bool {
    if end.is_none() && !line.contains('<') {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    if let Some(closing) = *end {
        if lower.contains(closing) {
            *end = None;
        }
        return true;
    }
    let opening = [
        ("<!--", "-->"),
        ("<pre", "</pre>"),
        ("<code", "</code>"),
        ("<script", "</script>"),
        ("<style", "</style>"),
    ]
    .into_iter()
    .filter_map(|(prefix, closing)| {
        lower.match_indices(prefix).find_map(|(offset, _)| {
            let after = &lower[offset + prefix.len()..];
            (prefix == "<!--"
                || after.is_empty()
                || after
                    .starts_with(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '>' | '/')))
            .then_some((offset, after, closing))
        })
    })
    .min_by_key(|(offset, _, _)| *offset);
    if let Some((_, after, closing)) = opening {
        if !after.contains(closing) {
            *end = Some(closing);
        }
        return true;
    }
    false
}

fn append_rule_line(paragraph: &mut String, paragraph_start: bool, line: &str) {
    // Positive rule must be the start of its own paragraph. Bound only
    // this possible declaration, not the rest of the tool manual.
    if paragraph.is_empty() && (!paragraph_start || !line.starts_with("Completion")) {
        return;
    }
    if paragraph.len() + line.len() + 1 > MAX_DECLARATION_BYTES {
        paragraph.clear();
        return;
    }
    if !paragraph.is_empty() {
        paragraph.push(' ');
    }
    paragraph.push_str(line);
}

fn completion_paragraph(paragraph: &str) -> bool {
    let normalized = paragraph.split_whitespace().collect::<Vec<_>>().join(" ");
    // Only the published positive rule and its known optional title
    // clarification are valid. A negated/exemplary suffix is not.
    normalized
        .strip_prefix(COMPLETION_RULE)
        .is_some_and(|rest| rest.is_empty() || rest == TITLE_RULE)
}

fn continuation_row(line: &str) -> bool {
    let line = line.strip_prefix('|').unwrap_or(line);
    let line = line.strip_suffix('|').unwrap_or(line);
    let mut cells = line.split('|');
    match (cells.next(), cells.next(), cells.next()) {
        (Some(action), Some(rule), None) => {
            action
                .split_whitespace()
                .eq(CONTINUE_CASE.split_whitespace())
                && rule.split_whitespace().eq(CONTINUE_RULE.split_whitespace())
        }
        _ => false,
    }
}

enum Probe {
    Pending,
    Ordinary,
    Complete(usize),
}

/// A bounded, anchored token parser; no substring recognition of assistant
/// output. The title supports escaped quotes/backslashes, but no control
/// characters, empty titles, or suffix attached to the closing brace.
fn parse_marker(text: &str, ended: bool) -> Probe {
    let incomplete = || {
        if ended {
            Probe::Ordinary
        } else {
            Probe::Pending
        }
    };
    if MARKER_PREFIX.starts_with(text) {
        return incomplete();
    }
    let Some(title) = text.strip_prefix(MARKER_PREFIX) else {
        return Probe::Ordinary;
    };
    let mut escaped = false;
    let mut non_space = false;
    for (offset, ch) in title.char_indices() {
        let end = MARKER_PREFIX.len() + offset + ch.len_utf8();
        if end >= MAX_MARKER_BYTES || ch.is_control() {
            return Probe::Ordinary;
        }
        if escaped {
            if !matches!(ch, '\\' | '"') {
                return Probe::Ordinary;
            }
            escaped = false;
            non_space = true;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            if !non_space {
                return Probe::Ordinary;
            }
            let suffix = &text[end..];
            if suffix.is_empty() {
                return incomplete();
            }
            let Some(after) = suffix.strip_prefix('}') else {
                return Probe::Ordinary;
            };
            return match after.chars().next() {
                None if ended => Probe::Complete(end + 1),
                None => Probe::Pending,
                Some(ch) if ch.is_whitespace() => Probe::Complete(end + 1),
                Some(_) => Probe::Ordinary,
            };
        } else {
            non_space |= !ch.is_whitespace();
        }
    }
    incomplete()
}

pub(super) struct BrowserCompletion {
    probing: bool,
    block: Option<u64>,
    prefix: String,
    matched: bool,
    non_ws_text_at_marker: usize,
    output_index_after_marker: usize,
    has_tool: bool,
}

impl BrowserCompletion {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            probing: enabled,
            block: None,
            prefix: String::new(),
            matched: false,
            non_ws_text_at_marker: 0,
            output_index_after_marker: 0,
            has_tool: false,
        }
    }

    pub(super) fn start(
        &mut self,
        state: &mut MapperState,
        index: u64,
        data: &Value,
    ) -> Vec<Bytes> {
        if self.block.is_some() {
            return self.flush(state);
        }
        if data["type"] != "text" && !self.prefix.is_empty() {
            return self.flush(state);
        }
        if data["type"] == "text" && self.probing {
            // Standard Messages streaming uses a zero-length text block
            // start. Preserve the legacy path for other block shapes.
            if data["text"] == "" {
                self.block = Some(index);
            } else {
                return self.flush(state);
            }
        }
        if data["type"] == "tool_use" {
            self.has_tool = true;
            return self.flush(state);
        }
        if data["type"] == "server_tool_use" {
            return self.flush(state);
        }

        Vec::new()
    }

    // The caller drains this on terminal/error events as ordinary text, so a
    // partial prefix is never classified as a lifecycle directive.
    pub(super) fn flush(&mut self, state: &mut MapperState) -> Vec<Bytes> {
        self.probing = false;
        self.block = None;
        let text = std::mem::take(&mut self.prefix);
        if text.is_empty() {
            Vec::new()
        } else {
            state.text_delta(&text)
        }
    }

    fn resolve(&mut self, state: &mut MapperState, ended: bool) -> Vec<Bytes> {
        match parse_marker(&self.prefix, ended) {
            Probe::Pending => Vec::new(),
            Probe::Ordinary => self.flush(state),
            Probe::Complete(length) => {
                self.probing = false;
                self.block = None;
                self.matched = true;
                let text = std::mem::take(&mut self.prefix);
                let mut events = state.text_delta(&text[..length]);
                events.extend(state.finish_text(AssistantMessagePhase::Commentary));
                self.non_ws_text_at_marker = state.emitted_non_ws_text;
                self.output_index_after_marker = state.output.len();
                let answer = &text[length..];
                if !answer.is_empty() {
                    events.extend(state.text_delta(answer));
                }
                events
            }
        }
    }

    pub(super) fn delta(&mut self, state: &mut MapperState, index: u64, text: &str) -> Vec<Bytes> {
        if self.probing && self.block == Some(index) {
            // Retain only the possible token and one UTF-8 delimiter,
            // even when the provider sends the whole answer in one delta.
            let mut end = text.len().min(MAX_MARKER_BYTES + 4 - self.prefix.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.prefix.push_str(&text[..end]);
            let mut events = self.resolve(state, false);
            if end < text.len() {
                if self.probing {
                    events.extend(self.flush(state));
                }
                let remainder = &text[end..];
                events.extend(state.text_delta(remainder));
            }
            return events;
        }
        let mut events = if self.probing {
            self.flush(state)
        } else {
            Vec::new()
        };
        events.extend(state.text_delta(text));
        events
    }

    pub(super) fn stop(&mut self, state: &mut MapperState, index: u64) -> Vec<Bytes> {
        if self.probing && self.block == Some(index) {
            self.block = None;
            // A complete marker is delimited by this block boundary. An
            // incomplete prefix can continue in the next adjacent text
            // block; resolve/flush only after a decisive byte or terminal.
            if matches!(parse_marker(&self.prefix, true), Probe::Complete(_)) {
                return self.resolve(state, true);
            }
        }
        Vec::new()
    }

    pub(super) fn needs_answer(&self, state: &MapperState) -> bool {
        if !self.matched || self.has_tool || state.emitted_non_ws_text > self.non_ws_text_at_marker
        {
            return false;
        }
        let delivered_tools = state
            .output
            .get(self.output_index_after_marker.min(state.output.len())..)
            .unwrap_or(&[])
            .iter()
            .filter(|item| {
                matches!(
                    item.get("type").and_then(Value::as_str),
                    Some(
                        "function_call"
                            | "custom_tool_call"
                            | "tool_search_call"
                            | "web_search_call"
                    )
                )
            })
            .count();
        delivered_tools == 0
    }

    pub(super) fn end_turn(&self, state: &mut MapperState) -> Option<Vec<Bytes>> {
        if !self.needs_answer(state) {
            return None;
        }
        let mut events = state.finish_text(AssistantMessagePhase::Commentary);
        // A missing answer is neither a token limit, filter nor interruption.
        // The standard optional reason is absent: Codex treats incomplete as
        // a terminal error without another generation attempt.
        if let Some(incomplete) = state.emit_incomplete_chat(None) {
            events.push(incomplete);
        }
        Some(events)
    }
}
