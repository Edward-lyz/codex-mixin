use std::collections::BTreeMap;

use serde::de::value::MapDeserializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MessageRequest {
    pub model: String,
    pub max_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u64>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<ContentBlock>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub role: String,
    pub content: Vec<ContentBlock>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type")]
pub enum ContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(rename = "image")]
    Image { source: Value },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult { tool_use_id: String, content: Value },
}

pub type Tool = Value;

#[derive(Debug, Deserialize)]
pub struct ModelsResponse {
    #[serde(deserialize_with = "deserialize_catalog_models")]
    pub data: Vec<ModelInfo>,
}

// A relay may return an API error alongside plausible model data, even on
// HTTP 200. Inspect only the envelope so token limits never pass through f64.
pub(crate) fn models_response_envelope(body: &str) -> serde_json::Result<Value> {
    let fields: BTreeMap<String, &RawValue> = serde_json::from_str(body)?;
    let mut envelope = serde_json::Map::new();
    for (key, raw) in fields {
        if matches!(key.as_str(), "error" | "type" | "message" | "detail") {
            envelope.insert(key, serde_json::from_str(raw.get())?);
        }
    }
    Ok(Value::Object(envelope))
}

pub(crate) fn is_json_api_error_value(value: &Value) -> bool {
    value.get("error").is_some()
        || (value.get("type").and_then(Value::as_str) == Some("error")
            && value.get("message").is_some())
}

fn deserialize_catalog_models<'de, D>(deserializer: D) -> Result<Vec<ModelInfo>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Keep the last duplicate key and the original spelling of each number.
    // A float could round an invalid limit to a plausible whole token count.
    let models = Vec::<BTreeMap<String, Box<RawValue>>>::deserialize(deserializer)?;
    models
        .into_iter()
        .map(|mut fields| {
            if let Some(name) = fields.remove("name")
                && fields.get("display_name").is_none_or(|v| v.get() == "null")
            {
                fields.insert("display_name".to_owned(), name);
            }
            // LiteLLM may only advertise an input limit. Remove all aliases
            // before serde checks for duplicate fields, even after a match.
            let [context_window, max_output_tokens] = [
                ["context_window", "context_length", "max_input_tokens"],
                ["max_output_tokens", "max_tokens", "max_completion_tokens"],
            ]
            .map(|keys| {
                let limits = keys.map(|key| {
                    let value = fields.remove(key)?;
                    let limit = catalog_token_limit(&value);
                    if limit.is_none() && !matches!(value.get(), "null" | "0") {
                        tracing::debug!(field = key, "ignoring malformed catalog token limit");
                    }
                    limit
                });
                limits.into_iter().flatten().next()
            });
            let fields = fields.iter().map(|(k, v)| (k.as_str(), v.as_ref()));
            let mut model =
                ModelInfo::deserialize(MapDeserializer::<_, serde_json::Error>::new(fields))
                    .map_err(<D::Error as serde::de::Error>::custom)?;
            model.context_window = context_window;
            model.max_output_tokens = max_output_tokens;
            Ok(model)
        })
        .collect()
}

// Codex reads windows as signed 64-bit integers. Compare the decimal point
// with the last nonzero digit to accept 6e5 or 600000.0 without rounding.
fn catalog_token_limit(value: &RawValue) -> Option<u64> {
    let raw = value.get();
    if !raw.as_bytes().first()?.is_ascii_digit() {
        return None;
    }
    if let Ok(tokens) = raw.parse::<i64>() {
        return (tokens > 0).then_some(tokens as u64);
    }
    let (mantissa, exponent) = match raw.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<isize>().ok()?),
        None => (raw, 0),
    };
    let point = mantissa
        .find('.')
        .unwrap_or(mantissa.len())
        .checked_add_signed(exponent)?;
    let digits = mantissa.replace('.', "");
    let significant = digits.trim_end_matches('0');
    let zeros = u32::try_from(point.checked_sub(significant.len())?).ok()?;
    let tokens = significant
        .parse::<i64>()
        .ok()?
        .checked_mul(10_i64.checked_pow(zeros)?)?;
    u64::try_from(tokens).ok()
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default, alias = "name", skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub created: Option<u64>,
    #[serde(default)]
    pub owned_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_type: Option<String>,
    #[serde(
        default,
        alias = "context_length",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_window: Option<u64>,
    #[serde(
        default,
        alias = "max_tokens",
        alias = "max_completion_tokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<super::types::ProviderProtocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_image: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_thinking: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_web_search: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_search: Option<bool>,
    /// Route-local capability for the downstream Codex catalog. Never import
    /// this from upstream JSON or overwrite the upstream's native capability.
    #[serde(skip)]
    pub gateway_client_search_bridge: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_function_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability_probe_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities_probed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<OpenRouterModelArchitecture>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_parameters: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Value>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct OpenRouterModelArchitecture {
    #[serde(default)]
    pub input_modalities: Vec<String>,
}
