//! Project replayed tool identities at the destination boundary only. The
//! canonical ID can carry opaque state needed on the next Gemini turn.
use std::collections::{BTreeSet, HashMap, HashSet};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::digest::{SHA256, digest};
use serde_json::Value;

const MAX_RESPONSES_CALL_ID: usize = 64;
const ALIAS_PREFIX: &str = "call_mx_";

fn tool_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str).is_some_and(|t| {
        t.ends_with("_call") || t.ends_with("_call_output") || t == "tool_search_output"
    })
}

fn exceeds_limit(id: &str) -> bool {
    id.len() > MAX_RESPONSES_CALL_ID && id.chars().count() > MAX_RESPONSES_CALL_ID
}

// Ordinary providers own their call IDs, including strings that look exactly
// like a legacy Gemini carrier. Record provenance when Mixin actually wraps a
// signed Gemini call. Keep the client-facing call_id and its old decoder intact.
// The existing opaque item ID binds a fresh nonce to that exact call_id.
pub(super) fn gemini_item_id(kind: &str, id: &str) -> String {
    let nonce = uuid::Uuid::new_v4();
    let tag = URL_SAFE_NO_PAD.encode(uuid::Uuid::new_v5(&nonce, id.as_bytes()).as_bytes());
    format!("{kind}_mxg_{}_{tag}", nonce.simple())
}

fn signed_gemini_item(item: &Value, id: &str) -> bool {
    let Some(kind) = item.get("type").and_then(Value::as_str) else {
        return false;
    };
    let prefix = match kind {
        "function_call" | "tool_search_call" => "fc_mxg_",
        "custom_tool_call" => "ctc_mxg_",
        _ => return false,
    };
    let Some((nonce, tag)) = item
        .get("id")
        .and_then(Value::as_str)
        .and_then(|v| v.strip_prefix(prefix))
        .and_then(|v| v.split_once('_'))
    else {
        return false;
    };
    let Ok(nonce) = uuid::Uuid::try_parse(nonce) else {
        return false;
    };
    tag == URL_SAFE_NO_PAD.encode(uuid::Uuid::new_v5(&nonce, id.as_bytes()).as_bytes())
}

fn call_id(item: &Value) -> Option<&str> {
    if !tool_item(item) {
        return None;
    }
    item.get("call_id").and_then(Value::as_str)
}

/// If an actual ID in a new socket delta claims our alias namespace, the
/// previous wire prefix cannot be renamed retroactively. Send full history
/// statelessly on the same socket so both identities are unambiguous.
pub(crate) fn delta_needs_full_input(body: &Value, history: &[Value]) -> bool {
    let Some(delta) = body.get("input").and_then(Value::as_array) else {
        return false;
    };
    delta
        .iter()
        .filter_map(call_id)
        .any(|id| id.starts_with(ALIAS_PREFIX))
        && history[..history.len().saturating_sub(delta.len())]
            .iter()
            .any(|item| {
                call_id(item).is_some_and(|id| exceeds_limit(id) || signed_gemini_item(item, id))
            })
}

fn wire_aliases(
    input: &[Value],
    history: Option<&[Value]>,
    strict: bool,
) -> HashMap<String, String> {
    let mut aliases = HashMap::new();
    // Without a candidate, do not allocate or walk the socket's archive. A
    // signature-looking output is only a reason to check provenance in history.
    if !input
        .iter()
        .filter_map(call_id)
        .any(|id| (strict && exceeds_limit(id)) || id.contains("_ts_"))
    {
        return aliases;
    }
    let mut reserved = HashSet::new();
    let mut bounded = BTreeSet::new();
    let mut signed = BTreeSet::new();
    let mut native = HashSet::new();
    for item in history.into_iter().flatten().chain(input) {
        let Some(id) = call_id(item) else {
            continue;
        };
        reserved.insert(id);
        if strict && exceeds_limit(id) {
            bounded.insert(id);
        } else if item["type"].as_str().is_some_and(|t| t.ends_with("_call")) && id.contains("_ts_")
        {
            if signed_gemini_item(item, id) {
                signed.insert(id);
            } else {
                native.insert(id);
            }
        }
    }
    // A bare output or a reused name with inconsistent origin is not proof.
    bounded.extend(signed.into_iter().filter(|id| !native.contains(id)));
    let mut used = HashSet::new();
    for id in bounded {
        let hash = URL_SAFE_NO_PAD.encode(digest(&SHA256, id.as_bytes()).as_ref());
        let base = format!("{ALIAS_PREFIX}{hash}");
        let mut alias = base.clone();
        let mut n = 0;
        while reserved.contains(alias.as_str()) || used.contains(&alias) {
            n += 1;
            alias = format!("{base}_{n}");
        }
        used.insert(alias.clone());
        aliases.insert(id.to_owned(), alias);
    }
    aliases
}

#[derive(Default)]
pub(crate) struct Projection(Vec<(usize, &'static str, Value)>);

impl Projection {
    /// A live socket can send only new input but select aliases against the
    /// full replay. Native IDs owned by a compatible upstream stay intact.
    pub(crate) fn apply(body: &mut Value, history: Option<&[Value]>, strict: bool) -> Self {
        let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
            return Self::default();
        };
        let mut saved = Self::default();
        let aliases = wire_aliases(input, history, strict);
        for (index, item) in input
            .iter_mut()
            .enumerate()
            .filter(|(_, item)| tool_item(item))
        {
            if let Some(fields) = item.as_object_mut() {
                if let Some(id) = fields.get_mut("call_id")
                    && let Some(alias) = id.as_str().and_then(|id| aliases.get(id))
                {
                    saved.0.push((
                        index,
                        "call_id",
                        std::mem::replace(id, Value::String(alias.clone())),
                    ));
                }
                for key in ["thoughtSignature", "thought_signature"] {
                    if let Some(value) = fields.remove(key) {
                        saved.0.push((index, key, value));
                    }
                }
            }
        }
        saved
    }

    pub(crate) fn restore(self, body: &mut Value) {
        if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
            for (index, key, value) in self.0 {
                if let Some(item) = input.get_mut(index).and_then(Value::as_object_mut) {
                    item.insert(key.to_owned(), value);
                }
            }
        }
    }
}
