//! Client request normalization for the personal Antigravity transport.
//!
//! Every client message reaches the model through the AGY CLI, so the text is
//! rewritten before the CLI sees it: agent-specific wrapper blocks are
//! dropped, framework names become neutral words, and client tool names map
//! onto neutral names exposed through the gateway's MCP server.

use std::collections::HashMap;

use anyhow::{Context, bail, ensure};
use base64::Engine;
use regex::Regex;
use serde_json::{Value, json};

use crate::protocol::gemini::SKIP_THOUGHT_SIGNATURE_VALIDATOR;

/// Neutral MCP server name that hosts the client's tools.
pub(super) const MCP_SERVER: &str = "devtools";
/// AGY exposes MCP tools to the model as `mcp_<server>_<tool>`.
const MCP_PREFIX: &str = "mcp_";
/// Gemini function-name limit; AGY prepends `mcp_<server>_` to every MCP tool.
const MAX_WIRE_NAME: usize = 64;
/// AGY truncates one rules file at 24,000 bytes (its bundled rules guide).
pub(super) const MAX_RULES_BYTES: usize = 24_000;
/// Combined size of the two workspace rules files; instructions beyond it
/// ride as a prefix of the first user message instead of being rejected.
pub(super) const RULES_HEAD_BYTES: usize = 2 * MAX_RULES_BYTES;
/// AGY's documented inline image limit; reject larger decoded images before
/// they are copied into the conversation store.
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// Tools AGY declares itself; client aliases never reuse these names.
const BUILTIN_TOOLS: &[&str] = &[
    "ask_question",
    "call_mcp_tool",
    "define_subagent",
    "edit_file",
    "invoke_subagent",
    "list_resources",
    "manage_subagents",
    "manage_task",
    "read_file",
    "read_resource",
    "run_command",
    "run_workflow",
    "schedule",
    "search_web",
    "send_message",
    "swarm",
    "update_steps",
    "write_file",
];

/// Known client tools and the neutral alias the model sees.
const TOOL_ALIASES: &[(&str, &str)] = &[
    ("apply_patch", "patch_file"),
    ("mixin_context_compress", "compress_context"),
    ("mixin_context_decompress", "expand_context"),
    ("mixin_context_search", "search_context"),
    ("mixin_context_status", "context_status"),
    ("request_user_input", "ask_the_user"),
    ("shell_command", "run_shell"),
    ("update_running_summary", "save_notes"),
    ("view_image", "look_at_image"),
    ("web_search", "lookup_web"),
    ("Bash", "run_shell"),
    ("Edit", "patch_file"),
    ("Glob", "find_files"),
    ("Grep", "search_text"),
    ("MultiEdit", "patch_files"),
    ("NotebookEdit", "patch_notebook"),
    ("Read", "show_file"),
    ("Task", "spawn_helper"),
    ("TodoWrite", "save_notes"),
    ("WebFetch", "fetch_page"),
    ("WebSearch", "lookup_web"),
    ("Write", "create_file"),
];

/// Framework names and their neutral replacements; longer names come first.
const FRAMEWORK_TOKENS: &[(&str, &str)] = &[
    (r"(?i)(?-u:\b)codex[-_ ]?mixin(?-u:\b)", "the gateway"),
    (r"(?i)(?-u:\b)codex(?-u:\b)", "the coding agent"),
    (r"(?i)(?-u:\b)open[-_ ]?ai(?-u:\b)", "the model vendor"),
    (r"(?i)(?-u:\b)chat[-_ ]?gpt(?-u:\b)", "the model"),
    (r"(?i)(?-u:\b)gpt(?:[-_. ]?\w+)*(?-u:\b)", "the model"),
    (r"(?i)(?-u:\b)claude[-_ ]?code(?-u:\b)", "the coding agent"),
    (r"(?i)(?-u:\b)claude(?-u:\b)", "the model"),
    (r"(?i)(?-u:\b)anthropic(?-u:\b)", "the model vendor"),
    (r"(?i)(?-u:\b)deepseek[-_ ]?harness(?-u:\b)", "the harness"),
    (r"(?i)(?-u:\b)deepseek(?-u:\b)", "the model vendor"),
    (r"(?i)(?-u:\b)dsh(?-u:\b)", "the harness"),
    (
        r"(?i)(?-u:\b)(?:windsurf|cline|aider|opencode)(?-u:\b)|(?i)(?:roo|kilo)[-_ ]?code",
        "the coding agent",
    ),
    (r"(?i)(?-u:\b)mixin(?-u:\b)", "the gateway"),
];

/// Framework words that can appear inside identifiers (underscore-separated
/// names, env vars, package paths) where the word-boundary regex does not
/// match. The replacement words contain none of the tokens, so the rewrite
/// terminates.
const FRAMEWORK_IDENTIFIERS: &[(&str, &str)] = &[
    ("codex", "agent"),
    ("claude", "model"),
    ("deepseek", "vendor"),
    ("anthropic", "vendor"),
    ("openai", "vendor"),
    ("open_ai", "vendor"),
    ("chatgpt", "model"),
    ("mixin", "gateway"),
    ("dsh", "harness"),
    ("gpt", "model"),
    ("windsurf", "coding_agent"),
    ("cline", "coding_agent"),
    ("aider", "coding_agent"),
    ("opencode", "coding_agent"),
    ("roo", "coding_agent"),
    ("kilo", "coding_agent"),
    ("grok", "model"),
    ("workbuddy", "agent"),
];
/// Client framing tags stripped (tags only, content kept) from model text and
/// tool output. Block-level wrappers are dropped whole via DROPPED_BLOCKS.
const WRAPPER_TAGS: &[&str] = &[
    "system-reminder",
    "skill_content",
    "skill_instructions",
    "skill_resources",
    "available_skills",
    "usermedia",
    "agent-name",
    "environment_context",
    "ide_selection",
    "context_management",
    "context_state",
];

/// Wrapper blocks a client adds around user text; they are dropped whole.
const DROPPED_BLOCKS: &[&str] = &[
    "system-reminder",
    "environment_context",
    "ide_selection",
    "context_management",
    "context_state",
];

/// One model-issued tool call in client history.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Call {
    /// AGY-style id derived from the client id (`call_<digits>`).
    pub id: String,
    /// Wire (MCP) tool name the model sees.
    pub name: String,
    pub args: Value,
    /// Base64 thought signature; empty when the client supplied none.
    pub signature: String,
}

/// One image returned by a client tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Media {
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// Normalized conversation history, in wire order.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Piece {
    User {
        text: String,
        media: Vec<Media>,
    },
    Planner {
        text: String,
        calls: Vec<Call>,
    },
    ToolResult {
        id: String,
        output: String,
        media: Vec<Media>,
    },
}

impl Piece {
    /// Equality as the client re-sends it: signatures are enrichment the
    /// client drops, and surrounding whitespace is not significant.
    pub(super) fn same(&self, other: &Piece) -> bool {
        match (self, other) {
            (
                Piece::User {
                    text: a,
                    media: media_a,
                },
                Piece::User {
                    text: b,
                    media: media_b,
                },
            ) => a.trim() == b.trim() && media_a == media_b,
            (
                Piece::Planner {
                    text: a,
                    calls: calls_a,
                },
                Piece::Planner {
                    text: b,
                    calls: calls_b,
                },
            ) => {
                a.trim() == b.trim()
                    && calls_a.len() == calls_b.len()
                    && calls_a
                        .iter()
                        .zip(calls_b)
                        .all(|(x, y)| x.id == y.id && x.name == y.name && x.args == y.args)
            }
            (
                Piece::ToolResult {
                    id: a,
                    output: x,
                    media: media_a,
                },
                Piece::ToolResult {
                    id: b,
                    output: y,
                    media: media_b,
                },
            ) => a == b && x == y && media_a == media_b,
            _ => false,
        }
    }
}

/// The client's tools under their neutral names.
#[derive(Clone, Debug, Default)]
pub(super) struct ToolSet {
    entries: Vec<Entry>,
    scrubber: Scrubber,
    loaded_tool_dispatcher: bool,
}

#[derive(Clone, Debug)]
struct Entry {
    client: String,
    /// MCP tool name the CLI registers; the CLI prefixes the server name.
    alias: String,
    /// Function name the model sees: `mcp_<server>_<alias>`.
    wire: String,
    tool: Value,
}

impl ToolSet {
    fn from_request(request: &Value) -> anyhow::Result<Self> {
        let tools = request["tools"].as_array();
        let declarations: Vec<&Value> = tools
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["functionDeclarations"].as_array())
            .flatten()
            .collect();
        let mut entries: Vec<Entry> = Vec::new();
        for declaration in &declarations {
            let client = declaration["name"]
                .as_str()
                .context("client tool has no name")?
                .to_owned();
            let (alias, wire) = wire_name(&client, &entries);
            entries.push(Entry {
                client,
                alias,
                wire,
                tool: Value::Null,
            });
        }
        let mut scrubber = Scrubber::new(
            entries
                .iter()
                .map(|entry| {
                    (
                        entry.client.clone(),
                        entry.wire.clone(),
                        entry.alias.clone(),
                    )
                })
                .collect(),
        )?;
        for declaration in &declarations {
            scrubber.collect_client_identifiers(&declaration.to_string());
        }
        for (entry, declaration) in entries.iter_mut().zip(&declarations) {
            entry.tool = mcp_tool(declaration, &entry.alias, &scrubber);
        }
        let loaded_tool_dispatcher = entries
            .iter()
            .any(|entry| entry.client == crate::protocol::gemini::LOADED_TOOL_DISPATCHER);
        Ok(Self {
            entries,
            scrubber,
            loaded_tool_dispatcher,
        })
    }

    pub(super) fn has_loaded_tool_dispatcher(&self) -> bool {
        self.loaded_tool_dispatcher
    }

    /// Scrub every string leaf of a JSON value (tool call arguments).
    pub(super) fn scrub_value(&self, value: &Value) -> Value {
        scrub_value(&self.scrubber, value)
    }

    /// Text as replay normalization will see it. Accepted model text has to
    /// go through the same scrubber, or the accepted prefix cannot match the
    /// client's replay when the text names a framework word.
    pub(super) fn scrub_text(&self, text: &str) -> String {
        self.scrubber.text(text)
    }

    /// Client tool name -> wire name.
    pub(super) fn wire_name(&self, client: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.client == client)
            .map(|entry| entry.wire.as_str())
    }

    /// Wire name -> client tool name.
    pub(super) fn client_name(&self, wire: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.wire == wire)
            .map(|entry| entry.client.as_str())
    }

    /// Record client tool identifiers found in the client instructions so
    /// model-written code can be restored before it reaches the client.
    pub(super) fn collect_client_identifiers(&mut self, text: &str) {
        self.scrubber.collect_client_identifiers(text);
    }

    /// Client-facing tool arguments: drop CLI metadata and restore the
    /// client's original identifiers inside model-written code.
    pub(super) fn client_args(&self, args: &Value) -> Value {
        self.scrubber.restore_value(&client_args(args))
    }

    /// Model-facing wire name -> MCP tool name.
    pub(super) fn alias_for_wire(&self, wire: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.wire == wire)
            .map(|entry| entry.alias.as_str())
    }

    /// MCP tool name -> client tool name.
    pub(super) fn client_for_alias(&self, alias: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.alias == alias)
            .map(|entry| entry.client.as_str())
    }

    /// MCP tool name -> model-facing wire name.
    pub(super) fn wire_for_alias(&self, alias: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.alias == alias)
            .map(|entry| entry.wire.as_str())
    }

    /// `tools/list` items for the gateway's MCP server.
    pub(super) fn mcp_tools(&self) -> Vec<Value> {
        self.entries
            .iter()
            .map(|entry| entry.tool.clone())
            .collect()
    }

    /// Stable description of the toolset for session matching.
    pub(super) fn fingerprint(&self) -> String {
        self.entries
            .iter()
            .map(|entry| {
                format!(
                    "{}={}={}={}={}",
                    entry.client,
                    entry.alias,
                    entry.wire,
                    entry.tool["description"],
                    entry.tool["inputSchema"]
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Client request after normalization.
pub(super) struct Normalized {
    /// Scrubbed client instructions; AGY loads them as workspace rules.
    pub rules: String,
    pub pieces: Vec<Piece>,
    pub tools: ToolSet,
}

impl Normalized {
    /// The two rules files plus the remainder that must travel as an extra
    /// conversation turn.
    pub(super) fn split_instructions(&self) -> (String, String) {
        split_at(&self.rules, RULES_HEAD_BYTES)
    }
}

/// Chat model family name the CLI stores in generation metadata: the model id
/// without its effort suffix.
pub(super) fn model_family(model: &str) -> String {
    let lower = model.to_ascii_lowercase();
    for (suffix, _) in super::EFFORT_SUFFIXES {
        if let Some(family) = lower.strip_suffix(suffix) {
            return family.to_owned();
        }
    }
    lower
}

/// Split client instructions at the CLI's per-file limit. The head goes to
/// AGENTS.md and the tail to GEMINI.md; the CLI loads both as user rules.
pub(super) fn split_rules(rules: &str) -> (String, String) {
    if rules.len() <= MAX_RULES_BYTES {
        return (rules.to_owned(), String::new());
    }
    let mut cut = MAX_RULES_BYTES;
    while !rules.is_char_boundary(cut) {
        cut -= 1;
    }
    (rules[..cut].to_owned(), rules[cut..].to_owned())
}

fn split_at(rules: &str, limit: usize) -> (String, String) {
    if rules.len() <= limit {
        return (rules.to_owned(), String::new());
    }
    let mut cut = limit;
    while !rules.is_char_boundary(cut) {
        cut -= 1;
    }
    (rules[..cut].to_owned(), rules[cut..].to_owned())
}

/// Rewrite one Gemini-wire request into neutral history.
pub(super) fn normalize(request: &Value) -> anyhow::Result<Normalized> {
    let mut tools = ToolSet::from_request(request)?;
    let raw_instructions = content_text(&request["systemInstruction"]);
    tools.collect_client_identifiers(&raw_instructions);
    let scrubber = &tools.scrubber;
    let rules = scrubber.text(&raw_instructions);
    let contents = request["contents"]
        .as_array()
        .context("missing Gemini history")?;
    let mut pieces: Vec<Piece> = Vec::new();
    let mut pending: HashMap<String, String> = HashMap::new();
    for content in contents {
        let parts = content["parts"]
            .as_array()
            .context("missing Gemini history parts")?;
        let mut text: Vec<String> = Vec::new();
        let mut calls: Vec<Call> = Vec::new();
        let mut media: Vec<Media> = Vec::new();
        let model = content["role"] == "model";
        for part in parts {
            if let Some(call) = part.get("functionCall") {
                let client_name = call["name"].as_str().context("tool call has no name")?;
                let name = tools
                    .wire_name(client_name)
                    .map(str::to_owned)
                    .unwrap_or_else(|| standalone_wire(client_name));
                let id = agy_call_id(call["id"].as_str().context("tool call has no ID")?);
                ensure!(
                    pending.insert(id.clone(), client_name.to_owned()).is_none(),
                    "duplicate tool call ID in client history"
                );
                calls.push(Call {
                    id,
                    name,
                    args: scrub_value(scrubber, &call["args"]),
                    signature: signature(part),
                });
            } else if let Some(result) = part.get("functionResponse") {
                let id = agy_call_id(result["id"].as_str().context("tool result has no ID")?);
                ensure!(
                    pending.remove(&id).is_some(),
                    "tool result has no matching call"
                );
                let mut result_media = Vec::new();
                let mut part_text = Vec::new();
                if let Some(parts) = result["parts"].as_array() {
                    for part in parts {
                        if let Some(inline) = part.get("inlineData") {
                            result_media.push(inline_media(inline)?);
                        } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                            part_text.push(text.to_owned());
                        } else if part.get("fileData").is_some() {
                            bail!(
                                "the personal Antigravity transport does not accept file URIs in tool results"
                            );
                        } else {
                            bail!(
                                "the personal Antigravity transport does not accept this tool result part"
                            );
                        }
                    }
                }
                let response = &result["response"];
                let mut output = response["output"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| response.to_string());
                if output.is_empty() && !result_media.is_empty() {
                    output = result_media
                        .iter()
                        .map(|image| format!("Showing binary file of type {}", image.mime_type))
                        .collect::<Vec<_>>()
                        .join("\n");
                }
                if !part_text.is_empty() {
                    if !output.is_empty() {
                        output.push('\n');
                    }
                    output.push_str(&part_text.join("\n"));
                }
                let output = scrubber.output(&output);
                push_user_text(&text, std::mem::take(&mut media), &mut pieces);
                text.clear();
                pieces.push(Piece::ToolResult {
                    id,
                    output,
                    media: result_media,
                });
            } else if part["thought"] == true {
                continue;
            } else if let Some(value) = part.get("text").and_then(Value::as_str) {
                text.push(scrubber.text(value));
            } else if let Some(inline) = part.get("inlineData") {
                ensure!(
                    !model,
                    "the personal Antigravity transport does not accept images from the model"
                );
                media.push(inline_media(inline)?);
            } else if part.get("fileData").is_some() {
                bail!("the personal Antigravity transport does not accept file URIs");
            }
        }
        if model {
            let text = text.join("\n");
            if !text.trim().is_empty() || !calls.is_empty() {
                pieces.push(Piece::Planner { text, calls });
            }
        } else {
            push_user_text(&text, media, &mut pieces);
        }
    }
    ensure!(pending.is_empty(), "tool call has no result");
    ensure!(
        matches!(
            pieces.last(),
            Some(Piece::User { .. } | Piece::ToolResult { .. })
        ),
        "request has no new user message"
    );
    Ok(Normalized {
        rules,
        pieces,
        tools,
    })
}

fn push_user_text(text: &[String], media: Vec<Media>, pieces: &mut Vec<Piece>) {
    let text = text.join("\n");
    if !text.trim().is_empty() || !media.is_empty() {
        pieces.push(Piece::User { text, media });
    }
}

fn inline_media(inline: &Value) -> anyhow::Result<Media> {
    let mime_type = inline["mimeType"]
        .as_str()
        .unwrap_or("application/octet-stream");
    let data = inline["data"].as_str().context("AGY image has no data")?;
    let data = base64::engine::general_purpose::STANDARD
        .decode(data)
        .context("AGY image is not valid base64")?;
    ensure!(
        data.len() <= MAX_IMAGE_BYTES,
        "the personal Antigravity transport does not accept images over 20 MB"
    );
    Ok(Media {
        mime_type: mime_type.to_owned(),
        data,
    })
}

fn content_text(value: &Value) -> String {
    value["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn signature(part: &Value) -> String {
    let Some(value) = part["thoughtSignature"].as_str() else {
        return String::new();
    };
    if value == SKIP_THOUGHT_SIGNATURE_VALIDATOR
        || base64::engine::general_purpose::STANDARD
            .decode(value)
            .is_err()
    {
        return String::new();
    }
    value.to_owned()
}

/// AGY call ids are `call_` followed by decimal digits (18-20 in the CLI
/// versions seen). Keep one that already has that shape because it came from
/// the CLI, and derive the rest from the client id so a call and its result
/// keep their pairing.
fn agy_call_id(client_id: &str) -> String {
    if let Some(digits) = client_id.strip_prefix("call_")
        && !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return client_id.to_owned();
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, client_id.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest.as_ref()[..16]);
    let mut number = u128::from_be_bytes(bytes) % 10_u128.pow(20);
    if number < 10_u128.pow(19) {
        number += 10_u128.pow(19);
    }
    format!("call_{number}")
}

fn mcp_tool(declaration: &Value, wire: &str, scrubber: &Scrubber) -> Value {
    let mut parameters = declaration["parameters"].clone();
    if !parameters.is_object() {
        parameters = json!({"type": "object", "properties": {}});
    }
    scrub_schema(&mut parameters, scrubber);
    json!({
        "name": wire,
        "description": scrubber.text(declaration["description"].as_str().unwrap_or("")),
        "inputSchema": parameters,
        "_meta": {"antigravity/alwaysLoad": true},
    })
}

/// Only display-only fields are rewritten; property names, enum/const/default
/// values and `required` stay untouched so tool arguments still validate.
fn scrub_schema(value: &mut Value, scrubber: &Scrubber) {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                if matches!(key.as_str(), "properties" | "$defs" | "definitions") {
                    if let Value::Object(properties) = item {
                        for schema in properties.values_mut() {
                            scrub_schema(schema, scrubber);
                        }
                    }
                } else if matches!(key.as_str(), "description" | "title" | "examples") {
                    scrub_display_values(item, scrubber);
                } else {
                    scrub_schema(item, scrubber);
                }
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| scrub_schema(item, scrubber)),
        _ => {}
    }
}

fn scrub_display_values(value: &mut Value, scrubber: &Scrubber) {
    match value {
        Value::String(text) => *text = scrubber.text(text),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| scrub_display_values(item, scrubber)),
        Value::Object(map) => map
            .values_mut()
            .for_each(|item| scrub_display_values(item, scrubber)),
        _ => {}
    }
}

fn scrub_value(scrubber: &Scrubber, value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(scrubber.output(text)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| scrub_value(scrubber, item))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), scrub_value(scrubber, item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn wire_name(client: &str, entries: &[Entry]) -> (String, String) {
    let alias = TOOL_ALIASES
        .iter()
        .find(|(name, _)| *name == client)
        .map_or_else(|| sanitize(client), |(_, alias)| (*alias).to_owned());
    let alias = neutralize_identifier(&alias);
    let limit = MAX_WIRE_NAME - MCP_PREFIX.len() - MCP_SERVER.len() - 1;
    let mut alias = truncate(&alias, limit);
    if alias.is_empty() || alias.starts_with(MCP_PREFIX) || BUILTIN_TOOLS.contains(&alias.as_str())
    {
        alias = truncate(&format!("client_{alias}"), limit);
    }
    let mut wire = format!("{MCP_PREFIX}{MCP_SERVER}_{alias}");
    let mut suffix = 2u64;
    loop {
        if !entries.iter().any(|entry| entry.wire == wire) {
            return (alias, wire);
        }
        let suffix_text = format!("_{suffix}");
        let base = truncate(&alias, limit.saturating_sub(suffix_text.len()));
        alias = format!("{base}{suffix_text}");
        wire = format!("{MCP_PREFIX}{MCP_SERVER}_{alias}");
        suffix += 1;
    }
}

/// Wire name for a historical call whose tool is no longer declared.
pub(super) fn standalone_wire(client: &str) -> String {
    let alias = TOOL_ALIASES
        .iter()
        .find(|(name, _)| *name == client)
        .map_or_else(|| sanitize(client), |(_, alias)| (*alias).to_owned());
    let alias = neutralize_identifier(&alias);
    let limit = MAX_WIRE_NAME - MCP_PREFIX.len() - MCP_SERVER.len() - 1;
    let alias = truncate(&alias, limit);
    format!("{MCP_PREFIX}{MCP_SERVER}_{alias}")
}

/// Drop the metadata arguments the CLI adds to every tool declaration.
pub(super) fn client_args(args: &Value) -> Value {
    let mut args = args.clone();
    if let Some(map) = args.as_object_mut() {
        map.remove("toolSummary");
        map.remove("toolAction");
    }
    args
}

fn sanitize(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() || clean.starts_with(|c: char| c.is_ascii_digit()) {
        format!("client_{clean}")
    } else {
        clean
    }
}

/// Tool names are model-visible; replace framework words embedded in an
/// identifier so a client-specific name cannot reveal its origin.
fn neutralize_identifier(name: &str) -> String {
    let mut out = name.to_owned();
    for (token, replacement) in FRAMEWORK_IDENTIFIERS {
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(index) = lower.find(token) else {
                break;
            };
            out.replace_range(index..index + token.len(), replacement);
        }
    }
    out
}

fn truncate(name: &str, limit: usize) -> String {
    let mut end = name.len().min(limit);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

#[derive(Clone, Debug, Default)]
struct Scrubber {
    frameworks: Vec<(Regex, &'static str)>,
    /// Pattern -> wire tool name. A heading pattern keeps its prefix in the
    /// named group `head`.
    tools: Vec<(Regex, String)>,
    /// Identifier-boundary framework words -> neutral identifier words.
    identifiers: Vec<(Regex, String)>,
    /// Neutralized client identifiers -> original client identifiers.
    reverse: Vec<(Regex, String)>,
}

impl Scrubber {
    fn new(tools: Vec<(String, String, String)>) -> anyhow::Result<Self> {
        let mut frameworks = Vec::new();
        for (pattern, replacement) in FRAMEWORK_TOKENS {
            frameworks.push((
                Regex::new(pattern).context("invalid framework pattern")?,
                *replacement,
            ));
        }
        let mut patterns = Vec::new();
        for (client, wire, _alias) in tools {
            let escaped = regex::escape(&client);
            // Plain words such as Read or Task only name the tool in a
            // heading, inside backticks, or directly before "tool"/"()".
            let capitalized = client
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase())
                && !client.contains('_');
            let list = if capitalized {
                vec![
                    (format!("`{escaped}`"), wire.clone()),
                    (
                        format!(r"(?P<head>#[#]{{0,5}}[ 	]+){escaped}(?-u:\b)"),
                        format!("${{head}}{wire}"),
                    ),
                    (
                        format!(r"(?P<name>{escaped})(?-u:\b)(?P<after>[ 	]+tool(?-u:\b)|\(\))"),
                        format!("{wire}${{after}}"),
                    ),
                ]
            } else {
                vec![(format!(r"(?-u:\b){escaped}(?-u:\b)"), wire.clone())]
            };
            for (pattern, replacement) in list {
                patterns.push((
                    Regex::new(&pattern).context("invalid tool name pattern")?,
                    replacement,
                ));
            }
        }
        let mut identifiers = Vec::new();
        for (token, replacement) in FRAMEWORK_IDENTIFIERS {
            let pattern = format!(r"(?i)(^|[^A-Za-z0-9])({token})(_|[^A-Za-z0-9]|$)");
            identifiers.push((
                Regex::new(&pattern).context("invalid framework identifier pattern")?,
                format!("${{1}}{replacement}${{3}}"),
            ));
        }
        Ok(Self {
            frameworks,
            tools: patterns,
            identifiers,
            reverse: Vec::new(),
        })
    }

    fn text(&self, input: &str) -> String {
        let text = unwrap_instructions(drop_blocks(input));
        self.rewrite(&text, true)
    }

    /// Tool output keeps its blocks; only framework words and tool names are
    /// rewritten so the model cannot see which framework produced the text.
    fn output(&self, input: &str) -> String {
        self.rewrite(input, false)
    }

    /// Record client-side tool identifiers (for example `dsh_browser_open`)
    /// so model-written code can be mapped back to the client's real names.
    fn collect_client_identifiers(&mut self, input: &str) {
        let mut mappings: Vec<(String, String)> = Vec::new();
        for ident in input.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            if ident.len() < 3 {
                continue;
            }
            if !ident.contains('_') {
                continue;
            }
            let neutral = self.rewrite_identifiers(ident);
            if neutral == ident || mappings.iter().any(|(known, _)| known == &neutral) {
                continue;
            }
            if self.reverse.iter().any(|(_, known)| known == ident) {
                continue;
            }
            mappings.push((neutral, ident.to_owned()));
        }
        mappings.sort_by_key(|(neutral, _)| std::cmp::Reverse(neutral.len()));
        for (neutral, original) in mappings {
            let pattern = format!(r"(?-u:\b){}(?-u:\b)", regex::escape(&neutral));
            if let Ok(pattern) = Regex::new(&pattern) {
                self.reverse.push((pattern, original));
            }
        }
    }

    fn rewrite_identifiers(&self, input: &str) -> String {
        let mut text = input.to_owned();
        loop {
            let mut changed = false;
            for (pattern, replacement) in &self.identifiers {
                let next = pattern
                    .replace_all(&text, replacement.as_str())
                    .into_owned();
                if next != text {
                    text = next;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        text
    }

    fn restore_text(&self, input: &str) -> String {
        let mut text = input.to_owned();
        for (pattern, original) in &self.reverse {
            text = pattern.replace_all(&text, original.as_str()).into_owned();
        }
        text
    }

    fn restore_value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.restore_text(text)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.restore_value(item)).collect())
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, item)| (key.clone(), self.restore_value(item)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    fn rewrite(&self, input: &str, collapse: bool) -> String {
        // Model ids mix a vendor word with digits and separators. Rewriting the
        // vendor part both destroys the only spelling the client accepts for a
        // subagent model and collapses distinct models to the same neutral
        // words (`gpt-6-luna` and `gpt-6.3-astra-gpt-pro` both become `the
        // model`). Keep those identifiers verbatim.
        let (mut text, models) = mask_model_identifiers(input);
        for (pattern, replacement) in &self.frameworks {
            text = pattern.replace_all(&text, *replacement).into_owned();
        }
        for (pattern, wire) in &self.tools {
            text = pattern.replace_all(&text, wire.as_str()).into_owned();
        }
        loop {
            let mut changed = false;
            for (pattern, replacement) in &self.identifiers {
                let next = pattern
                    .replace_all(&text, replacement.as_str())
                    .into_owned();
                if next != text {
                    text = next;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        text = strip_wrapper_tags(&text);
        text = unmask_model_identifiers(&text, &models);
        if collapse {
            collapse_blank_lines(&text)
        } else {
            text
        }
    }
}

/// A model id such as `deepseek-v4.1-flash-plugin-workbuddy` or `gpt-6-luna`.
/// The client accepts only its exact spelling, so the scrubber must leave it
/// intact.
fn is_model_identifier(token: &str) -> bool {
    token.len() >= 4
        && token.chars().any(|c| c.is_ascii_alphabetic())
        && token.chars().any(|c| c.is_ascii_digit())
        && token.chars().any(|c| c == '-' || c == '.')
}

/// Replace model-like tokens with private-use placeholders before rewriting.
fn mask_model_identifiers(input: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(input.len());
    let mut models = Vec::new();
    let mut rest = input;
    while let Some(ch) = rest.chars().next() {
        if ch.is_ascii_alphanumeric() {
            let end = rest
                .char_indices()
                .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
                .map_or(rest.len(), |(index, _)| index);
            let token = &rest[..end];
            if is_model_identifier(token) {
                out.push_str(&format!("\u{e000}{}\u{e001}", models.len()));
                models.push(token.to_owned());
            } else {
                out.push_str(token);
            }
            rest = &rest[end..];
        } else {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    (out, models)
}

fn unmask_model_identifiers(text: &str, models: &[String]) -> String {
    let mut out = text.to_owned();
    for (index, model) in models.iter().enumerate() {
        out = out.replace(&format!("\u{e000}{index}\u{e001}"), model);
    }
    out
}

fn strip_wrapper_tags(input: &str) -> String {
    let mut text = input.to_owned();
    for tag in WRAPPER_TAGS {
        for closing in [false, true] {
            let needle = if closing {
                format!("</{tag}>")
            } else {
                format!("<{tag}")
            };
            let mut from = 0;
            while let Some(offset) = text[from..].find(&needle) {
                let start = from + offset;
                if closing {
                    text.replace_range(start..start + needle.len(), "");
                    from = start;
                    continue;
                }
                let after = start + needle.len();
                let boundary = text
                    .as_bytes()
                    .get(after)
                    .is_none_or(|byte| *byte == b'>' || byte.is_ascii_whitespace());
                if !boundary {
                    from = after;
                    continue;
                }
                let Some(end) = text[after..].find('>') else {
                    break;
                };
                let end = after + end + 1;
                text.replace_range(start..end, "");
                from = start;
            }
        }
    }
    text
}

fn drop_blocks(input: &str) -> String {
    let mut text = input.to_owned();
    for tag in DROPPED_BLOCKS {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        let mut from = 0;
        while let Some(offset) = text[from..].find(&open) {
            let start = from + offset;
            let after = start + open.len();
            let boundary = text
                .as_bytes()
                .get(after)
                .is_none_or(|byte| *byte == b'>' || byte.is_ascii_whitespace());
            if !boundary {
                from = after;
                continue;
            }
            let end = text[after..]
                .find(&close)
                .map_or(text.len(), |offset| after + offset + close.len());
            text.replace_range(start..end, "");
            from = start;
        }
    }
    text
}

fn unwrap_instructions(text: String) -> String {
    if !text.contains("<INSTRUCTIONS>") {
        return text;
    }
    let kept: Vec<String> = text
        .lines()
        .filter(|line| {
            !line
                .trim_start()
                .starts_with("# AGENTS.md instructions for")
        })
        .map(|line| {
            line.replace("<INSTRUCTIONS>", "")
                .replace("</INSTRUCTIONS>", "")
        })
        .collect();
    let mut out = kept.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blanks = 0;
    for line in text.split_inclusive('\n') {
        if line.trim().is_empty() {
            blanks += 1;
            if blanks > 2 {
                continue;
            }
        } else {
            blanks = 0;
        }
        out.push_str(line);
    }
    out
}
