use serde_json::Value;

use super::analysis::{WORKSPACE_CONTEXT_PREFIXES, extract_message_text};
use super::routing::input_items;

/// Number of recent non-workspace user messages inspected when scoring a turn.
/// Routing on the recent conversation instead of only the final message avoids
/// misclassifying short follow-ups ("implement it", "go ahead") during a
/// complex multi-step task.
const RECENT_USER_WINDOW: usize = 4;
const RECENT_TOOL_OUTPUT_WINDOW: usize = 6;
const BYTES_PER_TOKEN_ESTIMATE: usize = 4;

/// Deterministic, zero-LLM-cost signals extracted for one Fusion turn.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct TurnSignals {
    pub(super) complexity: u8,
    pub(super) verifiability: u8,
    pub(super) failure_pressure: u8,
    pub(super) has_tools: bool,
    pub(super) has_coding_tools: bool,
    pub(super) has_images: bool,
    pub(super) context_tokens_est: usize,
    pub(super) user_turn_count: usize,
    pub(super) recent_tool_calls: usize,
}

const HIGH_COMPLEXITY_CUES: &[&str] = &[
    "refactor",
    "architect",
    "architecture",
    "migration",
    "migrate",
    "concurrency",
    "concurrent",
    "race condition",
    "deadlock",
    "memory leak",
    "security audit",
    "vulnerability",
    "performance",
    "benchmark",
    "optimize",
    "algorithm",
    "distributed",
    "redesign",
    "cross-cutting",
    "multi-file",
    "root cause",
    "end-to-end",
    "state machine",
    "protocol",
    "compiler",
    "parser",
    "scheduler",
    // CJK: refactor, architecture, migrate, concurrency, race, deadlock,
    // memory leak, security audit, optimize, algorithm, distributed, root cause, multi-file
    "\u{91cd}\u{6784}",
    "\u{67b6}\u{6784}",
    "\u{8fc1}\u{79fb}",
    "\u{5e76}\u{53d1}",
    "\u{7ade}\u{4e89}\u{6761}\u{4ef6}",
    "\u{6b7b}\u{9501}",
    "\u{5185}\u{5b58}\u{6cc4}\u{6f0f}",
    "\u{5b89}\u{5168}\u{5ba1}\u{8ba1}",
    "\u{6027}\u{80fd}\u{4f18}\u{5316}",
    "\u{7b97}\u{6cd5}",
    "\u{5206}\u{5e03}\u{5f0f}",
    "\u{6839}\u{56e0}",
    "\u{591a}\u{6587}\u{4ef6}",
];

const MEDIUM_COMPLEXITY_CUES: &[&str] = &[
    "implement",
    "debug",
    "fix",
    "bug",
    "failing",
    "error",
    "crash",
    "panic",
    "regression",
    "review",
    "audit",
    "design",
    "plan",
    "test",
    "coverage",
    "integrate",
    "endpoint",
    "schema",
    "patch",
    "workflow",
    "pipeline",
    // CJK: implement, diagnose, debug, fix, error, crash, regression, review, design, plan, test
    "\u{5b9e}\u{73b0}",
    "\u{6392}\u{67e5}",
    "\u{8c03}\u{8bd5}",
    "\u{4fee}\u{590d}",
    "\u{62a5}\u{9519}",
    "\u{5d29}\u{6e83}",
    "\u{56de}\u{5f52}",
    "\u{8bc4}\u{5ba1}",
    "\u{8bbe}\u{8ba1}",
    "\u{65b9}\u{6848}",
    "\u{6d4b}\u{8bd5}",
];

const ROUTINE_CUES: &[&str] = &[
    "typo",
    "rename",
    "format",
    "explain",
    "summarize",
    "what is",
    "what does",
    "translate",
    "comment",
    "docstring",
    "git status",
    "thanks",
    "thank you",
    // CJK: typo, rename, format, explain, summarize, translate, comment, hello, thanks
    "\u{62fc}\u{5199}",
    "\u{91cd}\u{547d}\u{540d}",
    "\u{683c}\u{5f0f}\u{5316}",
    "\u{89e3}\u{91ca}",
    "\u{603b}\u{7ed3}",
    "\u{7ffb}\u{8bd1}",
    "\u{6ce8}\u{91ca}",
    "\u{4f60}\u{597d}",
    "\u{8c22}\u{8c22}",
];

const GREETING_WORDS: &[&str] = &["hi", "hello", "hey"];

const SHORT_FOLLOWUP_CONTINUATIONS: &[&str] = &[
    "ok",
    "okay",
    "yes",
    "yep",
    "sure",
    "continue",
    "proceed",
    "go ahead",
    "do it",
    "implement it",
    "lgtm",
    // CJK: ok, continue, start, execute, go ahead
    "\u{597d}\u{7684}",
    "\u{7ee7}\u{7eed}",
    "\u{5f00}\u{59cb}",
    "\u{6267}\u{884c}",
    "\u{53ef}\u{4ee5}",
];

const VERIFIABLE_CUES: &[&str] = &[
    "cargo",
    "pytest",
    "npm ",
    "pnpm ",
    "make ",
    "build",
    "compile",
    "lint",
    "clippy",
    "test",
    "diff",
    "patch",
    "fix",
    "bug",
    "debug",
    "refactor",
    "migrate",
    "implement",
    "terminal",
    "command",
    "script",
    "verify",
    "benchmark",
    "pr ",
    "pull request",
    // CJK: test, compile, build, fix, debug, refactor, implement, verify, script, diagnose
    "\u{6d4b}\u{8bd5}",
    "\u{7f16}\u{8bd1}",
    "\u{6784}\u{5efa}",
    "\u{4fee}\u{590d}",
    "\u{8c03}\u{8bd5}",
    "\u{91cd}\u{6784}",
    "\u{5b9e}\u{73b0}",
    "\u{9a8c}\u{8bc1}",
    "\u{811a}\u{672c}",
    "\u{6392}\u{67e5}",
];

const FAILURE_OUTPUT_CUES: &[&str] = &[
    "error:",
    "error[e",
    "failed",
    "panicked",
    "traceback",
    "exception",
    "exit code",
    "non-zero",
    "syntax error",
    "cannot find",
    "type mismatch",
    "assertion",
    "timed out",
    "timeout",
    "permission denied",
];

const USER_CORRECTION_CUES: &[&str] = &[
    "still failing",
    "still broken",
    "doesn't work",
    "does not work",
    "didn't work",
    "did not work",
    "wrong",
    "try again",
    "regression",
    "not working",
    "fails with",
    "broke ",
    // CJK: still errors, still fails, wrong, unresolved, errored, doesn't work
    "\u{8fd8}\u{662f}\u{62a5}\u{9519}",
    "\u{4ecd}\u{7136}\u{5931}\u{8d25}",
    "\u{4e0d}\u{5bf9}",
    "\u{6ca1}\u{89e3}\u{51b3}",
    "\u{62a5}\u{9519}\u{4e86}",
    "\u{4e0d}\u{884c}",
];

const CODING_TOOL_HINTS: &[&str] = &[
    "exec", "shell", "bash", "terminal", "command", "patch", "edit", "write", "read", "grep",
    "glob", "search", "find", "file", "test", "run", "git",
];

pub(super) fn score_turn(body: &Value, archived_input: Option<&[Value]>) -> TurnSignals {
    let (has_tools, has_coding_tools) = inspect_tools(body);
    let mut user_messages: Vec<String> = Vec::new();
    let mut tool_outputs: Vec<String> = Vec::new();
    let mut recent_tool_calls = 0usize;
    let mut has_images = false;
    let mut total_bytes = estimate_header_bytes(body);

    if archived_input.is_none()
        && let Some(input) = body.get("input").and_then(Value::as_str)
    {
        total_bytes += input.len();
        if !input.trim().is_empty() {
            user_messages.push(input.to_owned());
        }
    } else {
        for item in archived_input
            .or_else(|| {
                body.get("input")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
            })
            .unwrap_or_default()
        {
            total_bytes += estimate_item_bytes(item);
            if !has_images && item_contains_image(item) {
                has_images = true;
            }
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    if item.get("role").and_then(Value::as_str) == Some("user") {
                        let text = extract_message_text(item);
                        let trimmed = text.trim_start();
                        if !trimmed.is_empty() && !is_workspace_context(trimmed) {
                            user_messages.push(text);
                        }
                    }
                }
                Some("function_call" | "custom_tool_call" | "tool_search_call") => {
                    recent_tool_calls += 1;
                }
                Some("function_call_output" | "custom_tool_call_output") => {
                    if let Some(output) = item.get("output").and_then(Value::as_str) {
                        tool_outputs.push(output.to_owned());
                    }
                }
                _ => {}
            }
        }
    }

    let user_turn_count = user_messages.len();
    let window_start = user_turn_count.saturating_sub(RECENT_USER_WINDOW);
    let recent_users = &user_messages[window_start..];
    let latest_user = recent_users.last().map(String::as_str).unwrap_or("");
    let earlier_users = if recent_users.len() > 1 {
        &recent_users[..recent_users.len() - 1]
    } else {
        &[]
    };

    let complexity = compute_complexity(
        body,
        latest_user,
        earlier_users,
        user_turn_count,
        recent_tool_calls,
    );
    let verifiability = compute_verifiability(
        body,
        recent_users,
        has_tools,
        has_coding_tools,
        recent_tool_calls,
    );
    let failure_pressure = compute_failure_pressure(latest_user, &tool_outputs);

    TurnSignals {
        complexity,
        verifiability,
        failure_pressure,
        has_tools,
        has_coding_tools,
        has_images,
        context_tokens_est: total_bytes / BYTES_PER_TOKEN_ESTIMATE,
        user_turn_count,
        recent_tool_calls,
    }
}

fn item_contains_image(item: &Value) -> bool {
    if matches!(
        item.get("type").and_then(Value::as_str),
        Some("input_image" | "image_url" | "image")
    ) {
        return true;
    }
    for field in ["content", "output"] {
        if let Some(parts) = item.get(field).and_then(Value::as_array)
            && parts.iter().any(|part| {
                matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("input_image" | "image_url" | "image")
                )
            })
        {
            return true;
        }
    }
    false
}

fn is_workspace_context(trimmed: &str) -> bool {
    WORKSPACE_CONTEXT_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

fn inspect_tools(body: &Value) -> (bool, bool) {
    let Some(tools) = body.get("tools").and_then(Value::as_array) else {
        return (false, false);
    };
    if tools.is_empty() {
        return (false, false);
    }
    let has_coding = tools.iter().any(|tool| {
        let name = tool
            .get("name")
            .or_else(|| tool.pointer("/function/name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        CODING_TOOL_HINTS.iter().any(|hint| name.contains(hint))
    });
    (true, has_coding)
}

fn compute_complexity(
    body: &Value,
    latest_user: &str,
    earlier_users: &[String],
    user_turn_count: usize,
    recent_tool_calls: usize,
) -> u8 {
    let latest_raw = score_message_complexity(latest_user);
    let earlier_peak = earlier_users
        .iter()
        .map(|message| score_message_complexity(message))
        .max()
        .unwrap_or(0);

    let trimmed = latest_user.trim();
    let lower = trimmed.to_ascii_lowercase();
    let is_short_followup = trimmed.chars().count() <= 48
        && contains_exact_or_phrase(&lower, SHORT_FOLLOWUP_CONTINUATIONS);

    // Combine current turn with conversation momentum so follow-ups inherit
    // context while genuinely trivial or explicit summary/explain turns stay cheap.
    let mut score: i32 = if is_short_followup && earlier_peak >= 45 {
        (earlier_peak as i32 * 3) / 4
    } else if latest_raw <= 20 {
        latest_raw as i32 + (earlier_peak as i32 / 6)
    } else {
        latest_raw as i32 + (earlier_peak as i32 / 3)
    };

    if user_turn_count >= 4 {
        score += 8;
    } else if user_turn_count >= 2 {
        score += 4;
    }
    if recent_tool_calls >= 3 {
        score += 10;
    } else if recent_tool_calls >= 1 {
        score += 5;
    }
    if is_plan_collaboration_mode(body) {
        score += 15;
    }
    score += client_effort_adjustment(body);

    score.clamp(0, 100) as u8
}

fn score_message_complexity(text: &str) -> u8 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let lower = trimmed.to_ascii_lowercase();
    let high_hits = count_cues(&lower, HIGH_COMPLEXITY_CUES).min(3) as i32;
    let medium_hits = count_cues(&lower, MEDIUM_COMPLEXITY_CUES).min(2) as i32;
    let greeting_hit = i32::from(contains_standalone_word(&lower, GREETING_WORDS));
    let routine_hits = (count_cues(&lower, ROUTINE_CUES) as i32 + greeting_hit).min(2);

    let mut score: i32 = 12;
    score += high_hits * 22;
    score += medium_hits * 10;

    let chars = trimmed.chars().count();
    if chars >= 2_500 {
        score += 24;
    } else if chars >= 1_000 {
        score += 16;
    } else if chars >= 300 {
        score += 10;
    } else if chars <= 32 && high_hits == 0 && medium_hits == 0 {
        score -= 6;
    }

    if trimmed.contains("```") {
        score += 10;
    }
    if looks_like_code_or_paths(trimmed) {
        score += 8;
    }
    if high_hits == 0 && medium_hits == 0 && routine_hits > 0 {
        score = score.min(20);
    } else if routine_hits > 0 && high_hits == 0 {
        score -= 6;
    }

    score.clamp(0, 100) as u8
}

fn compute_verifiability(
    body: &Value,
    recent_users: &[String],
    has_tools: bool,
    has_coding_tools: bool,
    recent_tool_calls: usize,
) -> u8 {
    let mut score: i32 = 0;
    if has_coding_tools {
        score += 35;
    } else if has_tools {
        score += 20;
    }
    if recent_tool_calls >= 3 {
        score += 25;
    } else if recent_tool_calls >= 1 {
        score += 15;
    }

    let combined = recent_users.join("\n").to_ascii_lowercase();
    let verifiable_hits = count_cues(&combined, VERIFIABLE_CUES).min(4) as i32;
    score += verifiable_hits * 11;

    if recent_users
        .iter()
        .any(|text| looks_like_code_or_paths(text))
    {
        score += 12;
    }
    if has_workspace_cwd_marker(body) {
        score += 10;
    }

    score.clamp(0, 100) as u8
}

fn compute_failure_pressure(latest_user: &str, tool_outputs: &[String]) -> u8 {
    let mut score: i32 = 0;
    let start = tool_outputs.len().saturating_sub(RECENT_TOOL_OUTPUT_WINDOW);
    for output in &tool_outputs[start..] {
        let lower = output.to_ascii_lowercase();
        let hits = count_cues(&lower, FAILURE_OUTPUT_CUES);
        if hits > 0 {
            score += 20 + (hits.min(3) as i32 * 5);
        }
    }
    let lower_user = latest_user.to_ascii_lowercase();
    let user_hits = count_cues(&lower_user, USER_CORRECTION_CUES).min(3) as i32;
    score += user_hits * 22;
    score.clamp(0, 100) as u8
}

fn client_effort_adjustment(body: &Value) -> i32 {
    match body.pointer("/reasoning/effort").and_then(Value::as_str) {
        Some("ultra" | "max") => 20,
        Some("xhigh") => 16,
        Some("high") => 10,
        Some("none" | "low") => -8,
        _ => 0,
    }
}

fn is_plan_collaboration_mode(body: &Value) -> bool {
    body.get("instructions")
        .and_then(Value::as_str)
        .is_some_and(|instructions| instructions.contains("Collaboration Mode: Plan"))
}

fn has_workspace_cwd_marker(body: &Value) -> bool {
    input_items(body).any(|item| {
        item.get("type").and_then(Value::as_str) == Some("message")
            && extract_message_text(item).contains("<cwd>")
    })
}

fn looks_like_code_or_paths(text: &str) -> bool {
    const MARKERS: [&str; 12] = [
        "src/",
        "tests/",
        ".rs",
        ".ts",
        ".tsx",
        ".py",
        ".go",
        ".js",
        "diff --git",
        "panicked at",
        "traceback",
        "stack trace",
    ];
    let lower = text.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
}

fn count_cues(haystack_lower: &str, cues: &[&str]) -> usize {
    cues.iter()
        .filter(|cue| haystack_lower.contains(**cue))
        .count()
}

fn contains_standalone_word(haystack_lower: &str, words: &[&str]) -> bool {
    haystack_lower
        .split(|ch: char| !ch.is_alphanumeric())
        .any(|token| !token.is_empty() && words.contains(&token))
}

fn contains_exact_or_phrase(lower: &str, phrases: &[&str]) -> bool {
    let trimmed = lower.trim_matches(|ch: char| ch.is_ascii_punctuation() || ch.is_whitespace());
    phrases
        .iter()
        .any(|phrase| trimmed == *phrase || trimmed.starts_with(phrase))
}

fn estimate_header_bytes(body: &Value) -> usize {
    let instructions = body
        .get("instructions")
        .and_then(Value::as_str)
        .map_or(0, str::len);
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, |tools| tools.len() * 256);
    instructions + tools
}

fn estimate_item_bytes(item: &Value) -> usize {
    match item.get("type").and_then(Value::as_str) {
        Some("message") => extract_message_text(item).len(),
        Some("function_call" | "custom_tool_call") => {
            item.get("arguments")
                .and_then(Value::as_str)
                .map_or(0, str::len)
                + 64
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            item.get("output")
                .and_then(Value::as_str)
                .map_or(0, str::len)
                + 32
        }
        _ => 64,
    }
}
