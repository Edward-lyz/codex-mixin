//! A Codex Responses Lite window may declare its functions once, then send
//! typed changes over subsequent turns. A normal replay is not such a window.
//! Only local protocol converters ask for this projection; native passthrough
//! keeps the original catalog, message metadata, and wire order.
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use serde_json::Value;

fn inventory(item: &Value) -> bool {
    item["type"] == "additional_tools" && item["role"] == "developer"
}

fn key(tool: &Value) -> Option<&str> {
    tool["name"].as_str().or_else(|| tool["type"].as_str())
}

fn update(tools: &mut Vec<Value>, changes: &[Value], namespaces: bool) -> Option<()> {
    let mut positions = HashMap::with_capacity(tools.len());
    for (i, tool) in tools.iter().enumerate() {
        positions.insert(key(tool)?.to_owned(), i);
    }
    for change in changes {
        let name = key(change)?;
        if let Some(&i) = positions.get(name) {
            let prior = &mut tools[i];
            if namespaces && prior["type"] == "namespace" && change["type"] == "namespace" {
                let children = change["tools"].as_array()?;
                if !children.is_empty() {
                    let mut members = std::mem::take(prior["tools"].as_array_mut()?);
                    update(&mut members, children, false)?;
                    *prior = change.clone();
                    prior["tools"] = Value::Array(members);
                    continue;
                }
            }
            *prior = change.clone();
        } else {
            positions.insert(name.to_owned(), tools.len());
            tools.push(change.clone());
        }
    }
    Some(())
}

fn withdraw(tools: &mut Vec<Value>, text: &str) -> Option<()> {
    // Codex renders custom/localized headings; the stable wire format is a
    // bullet per exact namespace/member. Text can only withdraw a declaration,
    // and only inside the developer's typed tools.removed_definition part.
    let keys: HashSet<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("- "))
        .collect();
    if keys.is_empty() {
        return None;
    }
    tools.retain_mut(|tool| {
        let Some(name) = key(tool) else { return false };
        if keys.contains(name) {
            return false;
        }
        if tool["type"] != "namespace" {
            return true;
        }
        let ns = name.to_owned();
        let Some(children) = tool["tools"].as_array_mut() else {
            return false;
        };
        children.retain(|t| key(t).is_some_and(|k| !keys.contains(format!("{ns}.{k}").as_str())));
        !children.is_empty()
    });
    Some(())
}

/// A supported window announces its base instruction as a typed harness
/// fragment. Bare historical declarations keep the legacy turn-local scope.
pub(super) fn window_prefix(input: &[Value]) -> bool {
    let Some((first, rest)) = input.split_first() else {
        return false;
    };
    if !inventory(first) {
        return false;
    }
    let Some(base) = rest.iter().find(|item| !inventory(item)) else {
        return false;
    };
    let meta = &base["internal_chat_message_metadata_passthrough"];
    base["type"] == "message"
        && base["role"] == "developer"
        && meta["content_item_kinds"]
            .as_array()
            .is_some_and(|k| k.as_slice() == ["model.base_instructions"])
        && meta["content_item_metadata"][0]["provenance"]["type"] == "harness"
        && meta["content_item_metadata"][0]["provenance"]["hook"] == false
}

/// A typed old history is not itself a protocol negotiation. Only project
/// a live, negotiated client window with no explicit top-level control.
pub(crate) fn for_request(body: &Value, negotiated: bool) -> Option<Cow<'_, [Value]>> {
    if !negotiated || body.get("tools").is_some() {
        return None;
    }
    declarations(body["input"].as_array()?)
}

pub(crate) fn scoped(
    body: &Value,
    negotiated: bool,
) -> Result<Cow<'_, [Value]>, crate::error::GatewayError> {
    match for_request(body, negotiated) {
        Some(tools) => Ok(tools),
        None => super::current_tool_declarations(body).map(Cow::Borrowed),
    }
}

/// Only declaration items can grant tools. Never infer a window from a
/// request ID, model name, or natural-language instruction.
pub(crate) fn declarations(input: &[Value]) -> Option<Cow<'_, [Value]>> {
    if !window_prefix(input) {
        return None;
    }
    // A freshly compacted Codex window starts with the active world state
    // (possibly retained user goals) and then its anchor. A leading catalog
    // separated from the anchor by old assistant/tool work is historical.
    if let Some(last_anchor) = input.iter().rposition(|i| {
        matches!(
            i["type"].as_str(),
            Some("compaction" | "context_compaction")
        )
    }) && input[..last_anchor]
        .iter()
        .any(|i| !inventory(i) && !matches!(i["role"].as_str(), Some("user" | "developer")))
    {
        return None;
    }
    let (first, rest) = input.split_first()?;
    apply_changes(Cow::Borrowed(first["tools"].as_array()?.as_slice()), rest)
}

pub(crate) fn apply_changes<'a>(
    mut catalog: Cow<'a, [Value]>,
    rest: &[Value],
) -> Option<Cow<'a, [Value]>> {
    for item in rest {
        if inventory(item) {
            let additions = item["tools"].as_array()?;
            if additions.is_empty() {
                catalog = Cow::Borrowed(&[]);
            } else if update(catalog.to_mut(), additions, true).is_none() {
                return Some(Cow::Borrowed(&[]));
            }
        } else if item["role"] == "developer" {
            let parts = item["content"].as_array()?;
            let kinds = item["internal_chat_message_metadata_passthrough"]["content_item_kinds"]
                .as_array()?;
            if parts.len() != kinds.len() {
                return None;
            }
            for (kind, part) in kinds.iter().zip(parts) {
                if kind == "tools.removed_definition"
                    && part["text"]
                        .as_str()
                        .and_then(|s| withdraw(catalog.to_mut(), s))
                        .is_none()
                {
                    return Some(Cow::Borrowed(&[]));
                }
            }
        }
    }
    Some(catalog)
}
