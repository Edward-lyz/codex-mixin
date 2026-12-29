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

fn needs_alias(id: &str, strict: bool) -> bool {
    // The marker is written by Gemini's encode_signature_in_call_id.
    id.split_once("_ts_").is_some_and(|(_, s)| {
        s.starts_with("gemini_")
            || s.starts_with("claude_")
            || s == super::gemini::SKIP_THOUGHT_SIGNATURE_VALIDATOR
    }) || (strict && id.len() > MAX_RESPONSES_CALL_ID && id.chars().count() > MAX_RESPONSES_CALL_ID)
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
            .any(|id| needs_alias(id, true))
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
        let mut aliases = HashMap::new();
        if input
            .iter()
            .filter_map(call_id)
            .any(|id| needs_alias(id, strict))
        {
            let ids = history
                .into_iter()
                .flatten()
                .chain(input.iter())
                .filter_map(call_id);
            let mut foreign = BTreeSet::new();
            let mut reserved = HashSet::new();
            for id in ids {
                if needs_alias(id, strict) {
                    foreign.insert(id);
                } else {
                    reserved.insert(id);
                }
            }
            let mut used = HashSet::new();
            for id in foreign {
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
        }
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
