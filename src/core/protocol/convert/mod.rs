use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::anthropic::{ContentBlock, Message, MessageRequest, Tool};
use crate::error::GatewayError;
use crate::protocol::ThinkingMode;

mod cache;
pub(crate) mod client_search;
pub(crate) mod collaboration;
mod content;
pub(crate) mod lite_window;
mod request;
mod thinking;
mod tool_map;
mod tools;

pub(crate) use cache::add_anthropic_cache_breakpoints;
pub(crate) use content::{
    agent_message_text, encode_anthropic_redacted_thinking, encode_anthropic_thinking,
    encode_anthropic_unsigned_thinking, encode_unsigned_thinking_replay, gateway_thinking_text,
    hoist_tool_result_media, is_gateway_thinking,
};
pub use request::ConvertedRequest;
pub(crate) use request::{native_messages_body, responses_to_anthropic};
pub use tool_map::ToolNameMap;
pub use tools::sanitize_tool_name;
pub(crate) use tools::{
    WebSearchTool, client_search_arguments, collect_active_tools, collect_declared_tools,
    collect_translated_tools, current_tool_declarations, custom_tool_description,
    turn_tool_declarations,
};
