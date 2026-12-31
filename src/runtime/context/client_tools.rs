//! Responses Lite puts the active client inventory in a leading developer
//! input item. It is a request control, not authority delegated by a checkpoint.
use std::borrow::Cow;
use std::sync::Arc;

use serde_json::Value;

use crate::error::GatewayError;

use super::checkpoint;

pub(crate) fn is_inventory(item: &Value) -> bool {
    item["type"] == "additional_tools" && item["role"] == "developer"
}

/// Live client authority travels outside JSON across retries and model
/// mapping. Only a concrete translating seat projects it onto its own body.
#[derive(Debug, Clone)]
pub(crate) enum LiveCatalog {
    Selected(Arc<[Value]>),
    Invalid(String),
}

impl LiveCatalog {
    pub(crate) fn capture(result: Result<Cow<'_, [Value]>, GatewayError>) -> Self {
        match result {
            Ok(tools) => Self::Selected(match tools {
                Cow::Owned(v) => Arc::from(v),
                Cow::Borrowed(v) => Arc::from(v),
            }),
            // Preserve the translator's validation error without rejecting a
            // native fallback that can forward the original representation.
            Err(GatewayError::BadRequest(detail)) => Self::Invalid(detail),
            Err(error) => Self::Invalid(error.to_string()),
        }
    }

    pub(crate) fn project(&self, body: &mut Value) -> Result<(), GatewayError> {
        fn internal(tool: &Value) -> bool {
            tool["name"]
                .as_str()
                .or_else(|| tool.pointer("/function/name").and_then(Value::as_str))
                .is_some_and(super::types::is_context_tool)
        }
        let catalog = match self {
            Self::Selected(tools) => tools,
            Self::Invalid(message) => return Err(GatewayError::BadRequest(message.clone())),
        };
        // Keep host tools and any explicit replacement made by a round hook.
        let extra = match body.get("tools") {
            None => &[][..],
            Some(Value::Array(tools)) if tools.iter().all(internal) => tools,
            Some(_) => return Ok(()),
        };
        let mut result: Vec<_> = catalog
            .iter()
            .filter(|tool| !internal(tool))
            .cloned()
            .collect();
        result.extend_from_slice(extra);
        body["tools"] = Value::Array(result);
        Ok(())
    }
}

/// The live side of an authenticated, restored response. A complete initial
/// directory may be reused only on the socket that subsequently accepted it.
#[derive(Clone)]
pub(crate) struct GrantCatalog {
    pub(crate) current: LiveCatalog,
    reusable: bool,
}

impl GrantCatalog {
    pub(crate) fn capture(body: &Value, lite: bool) -> Option<Self> {
        let input = body["input"].as_array()?;
        if !lite || body.get("tools").is_some() || !input.iter().any(is_inventory) {
            return None;
        }
        let window = crate::protocol::convert::lite_window::for_request(body, true);
        let complete = window.is_some()
            || (input.first().is_some_and(is_inventory) && !input[1..].iter().any(is_inventory));
        let current = LiveCatalog::capture(match window {
            Some(tools) => Ok(tools),
            None => crate::protocol::convert::current_tool_declarations(body).map(Cow::Borrowed),
        });
        Some(Self {
            current,
            reusable: complete && body.get("tool_choice").is_none_or(|v| v == "auto"),
        })
    }

    pub(crate) fn for_socket(&self) -> DeltaInventory {
        match &self.current {
            LiveCatalog::Selected(tools) if self.reusable => {
                DeltaInventory::LocalWindow(Arc::clone(tools))
            }
            _ => DeltaInventory::FullRequestRequired,
        }
    }
}

/// A truncated frame can reuse one unambiguous inventory only on the
/// connection/route/response that accepted it. Never reduce a narrowed or
/// dynamically updated authorization to just its earlier leading snapshot.
#[derive(Debug, Default)]
pub(crate) enum DeltaInventory {
    #[default]
    Absent,
    Current(Value),
    /// Complete verified client window, scoped to this socket/route/response.
    LocalWindow(Arc<[Value]>),
    FullRequestRequired,
}

impl DeltaInventory {
    pub(crate) fn live_catalog(&self) -> Option<LiveCatalog> {
        match self {
            Self::LocalWindow(tools) => Some(LiveCatalog::Selected(Arc::clone(tools))),
            _ => None,
        }
    }

    pub(crate) fn capture(body: &Value, scoped_lite: bool) -> Self {
        if !scoped_lite {
            return Self::Absent;
        }
        let Some(input) = body["input"].as_array() else {
            return Self::Absent;
        };
        let mut inventories = input
            .iter()
            .enumerate()
            .filter(|(_, item)| is_inventory(item));
        match inventories.next() {
            None if body["tools"].is_null()
                && body
                    .get("tool_choice")
                    .is_some_and(|choice| choice != "auto") =>
            {
                // An omitted inventory on a disabled turn is not a known empty
                // inventory. Switching back to auto must re-declare the scope.
                Self::FullRequestRequired
            }
            None => Self::Absent,
            Some((0, item))
                if inventories.next().is_none()
                    && body.get("tools").is_none()
                    && body
                        .get("tool_choice")
                        .is_none_or(|choice| choice == "auto") =>
            {
                Self::Current(item.clone())
            }
            Some(_) => Self::FullRequestRequired,
        }
    }
}

/// Per-response authority for a request naming a stored response id. The body
/// and response id prove history, not the previous socket's active tool scope.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum ChainScope {
    #[default]
    Ready,
    NeedDeclaration,
}

pub(crate) const RESEND_SCOPE: &str =
    "resend the full request with its current tool declarations and tool_choice";

impl ChainScope {
    pub(crate) fn check(self) -> anyhow::Result<()> {
        anyhow::ensure!(matches!(self, Self::Ready), RESEND_SCOPE);
        Ok(())
    }
}

/// Only the live request may authorize a declaration on a reconstructed view.
/// Preserve explicit post-checkpoint updates in their original positions.
#[derive(Debug)]
pub(crate) struct CheckpointTools {
    current: Option<Value>,
    updates: Vec<Value>,
    project_read_only_leading: bool,
    read_only_window: Option<Value>,
    pub(crate) chain_scope: ChainScope,
}

impl CheckpointTools {
    pub(crate) fn from_request(body: &Value, lite: bool, read_only: bool) -> Option<Self> {
        let input = body["input"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let anchor = input.iter().rposition(checkpoint::is_checkpoint_item);
        let unbound = anchor.is_none() && lite && body["previous_response_id"].is_string();
        if anchor.is_none() && !unbound {
            return None;
        }
        let current = input
            .first()
            .filter(|item| anchor != Some(0) && lite && is_inventory(item));
        let first_update = anchor.map_or(usize::from(current.is_some()), |i| i + 1);
        let updates: Vec<_> = input[first_update..]
            .iter()
            .filter(|item| is_inventory(item))
            .cloned()
            .collect();
        let chain_scope = if unbound
            && current.is_none()
            && updates.is_empty()
            && !body["tools"].is_array()
            && body["tool_choice"] != "none"
        {
            ChainScope::NeedDeclaration
        } else {
            ChainScope::Ready
        };
        // For local translation of a read-only checkpoint, the archived
        // assistant/user transitions must not invalidate this newly supplied
        // leading declaration. Only project the single live snapshot when
        // the ordinary declaration selector still selects that very item.
        // Explicit top-level declarations and later updates keep precedence.
        let project_read_only_leading = current
            .and_then(|item| item["tools"].as_array())
            .is_some_and(|declared| {
                body.get("tools").is_none()
                    && input.iter().filter(|item| is_inventory(item)).count() == 1
                    && crate::protocol::convert::current_tool_declarations(body)
                        .is_ok_and(|selected| std::ptr::eq(selected, declared.as_slice()))
            });
        Some(Self {
            current: current.cloned(),
            updates,
            project_read_only_leading,
            read_only_window: crate::protocol::convert::lite_window::for_request(
                body,
                lite && read_only,
            )
            .map(|tools| Value::Array(tools.into_owned())),
            chain_scope,
        })
    }

    /// A verified checkpoint's sole, still-current Lite inventory can be
    /// projected to top-level declarations for local protocol conversion.
    pub(crate) fn read_only_leading_tools(&self) -> Option<&Value> {
        if let Some(tools) = &self.read_only_window {
            return Some(tools);
        }
        if !self.project_read_only_leading {
            return None;
        }
        self.current.as_ref()?.get("tools")
    }

    pub(crate) fn live_read_only_catalog(&self, body: &Value) -> LiveCatalog {
        if let Some(tools) = self.read_only_leading_tools().and_then(Value::as_array) {
            return LiveCatalog::Selected(Arc::from(tools.as_slice()));
        }
        let input = body["input"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let start = input
            .iter()
            .rposition(checkpoint::is_checkpoint_item)
            .map_or(0, |i| i + 1);
        LiveCatalog::capture(
            crate::protocol::convert::turn_tool_declarations(&input[start..]).map(Cow::Borrowed),
        )
    }

    pub(crate) fn apply(&self, input: &mut Vec<Value>) {
        if self.updates.is_empty() {
            input.retain(|item| !is_inventory(item));
        } else {
            // Identical items can exist in the archive and suffix. Keep at
            // most the explicitly supplied count, preferring suffix positions.
            let mut updates = self.updates.iter().rev().peekable();
            input.reverse();
            input.retain(|item| {
                !is_inventory(item) || updates.next_if(|next| *next == item).is_some()
            });
            input.reverse();
        }
        if let Some(item) = &self.current {
            input.insert(0, item.clone());
        }
    }
}
