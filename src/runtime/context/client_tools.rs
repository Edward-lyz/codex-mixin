//! Responses Lite puts the active client inventory in a leading developer
//! input item. It is a request control, not authority delegated by a checkpoint.
use serde_json::Value;

use super::checkpoint;

pub(crate) fn is_inventory(item: &Value) -> bool {
    item["type"] == "additional_tools" && item["role"] == "developer"
}

/// A truncated frame can reuse one unambiguous inventory only on the
/// connection/route/response that accepted it. Never reduce a narrowed or
/// dynamically updated authorization to just its earlier leading snapshot.
#[derive(Debug, Default)]
pub(crate) enum DeltaInventory {
    #[default]
    Absent,
    Current(Value),
    FullRequestRequired,
}

impl DeltaInventory {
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

/// Only the live request may authorize a declaration on a reconstructed view.
/// Preserve explicit post-checkpoint updates in their original positions.
#[derive(Debug)]
pub(crate) struct CheckpointTools {
    current: Option<Value>,
    updates: Vec<Value>,
}

impl CheckpointTools {
    pub(crate) fn from_request(body: &Value, lite: bool) -> Option<Self> {
        let input = body["input"].as_array()?;
        let anchor = input.iter().rposition(checkpoint::is_checkpoint_item)?;
        Some(Self {
            current: input[..anchor]
                .first()
                .filter(|item| lite && is_inventory(item))
                .cloned(),
            updates: input[anchor + 1..]
                .iter()
                .filter(|item| is_inventory(item))
                .cloned()
                .collect(),
        })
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
