//! Project replayed tool identities at the official Responses wire boundary. The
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
            .filter_map(call_id)
            .any(exceeds_limit)
}

fn wire_aliases(input: &[Value], history: Option<&[Value]>) -> HashMap<String, String> {
    let mut aliases = HashMap::new();
    // The ordinary replay path allocates nothing and need not walk the
    // connection's stored prefix when no outgoing ID exceeds the limit.
    if !input.iter().filter_map(call_id).any(exceeds_limit) {
        return aliases;
    }
    let mut reserved = HashSet::new();
    let mut bounded = BTreeSet::new();
    for id in history
        .into_iter()
        .flatten()
        .chain(input)
        .filter_map(call_id)
    {
        if exceeds_limit(id) {
            bounded.insert(id);
        } else {
            reserved.insert(id);
        }
    }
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
    /// full replay. Call only at a bound official Responses destination.
    pub(crate) fn apply(body: &mut Value, history: Option<&[Value]>) -> Self {
        let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
            return Self::default();
        };
        let mut saved = Self::default();
        let aliases = wire_aliases(input, history);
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
