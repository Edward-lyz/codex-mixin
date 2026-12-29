use super::chat_tools::StreamingTool;
use super::*;

#[derive(Debug)]
pub(super) struct TextBlock {
    pub(super) output_index: usize,
    pub(super) item_id: String,
    pub(super) text: String,
    pub(super) annotations: Vec<Value>,
}

const WEB_SEARCH_CAPTION_PREFIX: &str = "Search results for query:";
const MAX_CAPTION_HOLD_BYTES: usize = 64;

#[derive(Debug)]
struct CaptionCandidate {
    block_index: u64,
    linked_tool_index: Option<u64>,
    text: String,
}

#[derive(Debug)]
pub(super) struct ThinkingBlock {
    pub(super) output_index: usize,
    pub(super) item_id: String,
    pub(super) thinking: String,
    pub(super) signature: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum AssistantMessagePhase {
    Commentary,
    FinalAnswer,
}

/// Outer response lifecycle phase. Guarantees at most one terminal event
/// (`response.completed`, `response.incomplete`, or `response.failed`) is emitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResponsePhase {
    Idle,
    Streaming,
    Completed,
    Incomplete,
    Failed,
}

impl AssistantMessagePhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Commentary => "commentary",
            Self::FinalAnswer => "final_answer",
        }
    }
}

#[derive(Debug)]
pub(super) struct ToolBlock {
    pub(super) id: Option<String>,
    pub(super) name: Option<String>,
    pub(super) start_input_json: String,
    pub(super) delta_input_json: String,
    pub(super) kind: ToolBlockKind,
}

#[derive(Debug)]
pub(super) enum ToolBlockKind {
    Function,
    WebSearch,
}

#[derive(Debug)]
pub(super) struct PendingWebSearch {
    pub(super) output_index: usize,
    pub(super) query: String,
}

#[derive(Debug)]
pub(super) struct MapperState {
    pub(super) response_id: String,
    pub(super) created_at: u64,
    response_metadata: Value,
    phase: ResponsePhase,
    pub(super) output: Vec<Value>,
    pub(super) current_text: Option<TextBlock>,
    caption_candidate: Option<CaptionCandidate>,
    open_anthropic_text_index: Option<u64>,
    block_start_caption_ok: bool,
    pub(super) emitted_non_ws_text: usize,
    pub(super) chat_reasoning: Option<TextBlock>,
    pub(super) thinking: HashMap<u64, ThinkingBlock>,
    pub(super) tools: HashMap<u64, ToolBlock>,
    pub(super) openai_tool_keys_by_index: HashMap<u64, u64>,
    openai_tool_keys_by_call: HashMap<(u64, String), u64>,
    pub(super) chat_tools: HashMap<u64, StreamingTool>,
    pub(super) pending_web_searches: HashMap<String, PendingWebSearch>,
    pub(super) ignored_web_searches: HashSet<String>,
    ignored_idless_web_searches: usize,
    pub(super) ignored_web_search_result_indexes: HashSet<u64>,
    pub(super) web_search_result_indexes: HashSet<u64>,
    pub(super) usage: Usage,
    attempt_metadata: Option<UpstreamAttemptMetadata>,
    pub(super) tool_names: ToolNameMap,
    pub(super) native_messages: bool,
    pub(super) native_usage: Value,
    pub(super) native_delta: Value,
    pub(super) native_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Usage {
    pub(super) input_tokens: Option<u64>,
    pub(super) input_reported: bool,
    pub(super) cached_tokens: Option<u64>,
    pub(super) cache_creation_tokens: Option<u64>,
    pub(super) output_tokens: Option<u64>,
    pub(super) reasoning_tokens: Option<u64>,
}

impl MapperState {
    pub(super) fn new(
        request: Value,
        tool_names: ToolNameMap,
        attempt_metadata: Option<UpstreamAttemptMetadata>,
    ) -> Self {
        let response_metadata = build_response_metadata(&request);
        Self {
            response_id: format!("resp_{}", Uuid::new_v4().simple()),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            response_metadata,
            phase: ResponsePhase::Idle,
            output: Vec::new(),
            current_text: None,
            caption_candidate: None,
            open_anthropic_text_index: None,
            block_start_caption_ok: false,
            emitted_non_ws_text: 0,
            chat_reasoning: None,
            thinking: HashMap::new(),
            tools: HashMap::new(),
            openai_tool_keys_by_index: HashMap::new(),
            openai_tool_keys_by_call: HashMap::new(),
            chat_tools: HashMap::new(),
            pending_web_searches: HashMap::new(),
            ignored_web_searches: HashSet::new(),
            ignored_idless_web_searches: 0,
            ignored_web_search_result_indexes: HashSet::new(),
            web_search_result_indexes: HashSet::new(),
            usage: Usage::default(),
            attempt_metadata,
            tool_names,
            native_messages: request
                .get("__mixin_native_messages")
                .and_then(Value::as_bool)
                == Some(true),
            native_usage: json!({}),
            native_delta: Value::Null,
            native_id: None,
        }
    }

    pub(super) fn is_terminal(&self) -> bool {
        matches!(
            self.phase,
            ResponsePhase::Completed | ResponsePhase::Incomplete | ResponsePhase::Failed
        )
    }

    /// Transition `Idle -> Streaming` and return the opening lifecycle events.
    pub(super) fn begin_stream(&mut self) -> Vec<Bytes> {
        if self.phase != ResponsePhase::Idle {
            return Vec::new();
        }
        self.phase = ResponsePhase::Streaming;
        let created = self.response_base_initial("in_progress");
        vec![
            encode_event(
                "response.created",
                &json!({"type":"response.created","response":created}),
            )
            .unwrap(),
            encode_event(
                "response.in_progress",
                &json!({"type":"response.in_progress","response":self.response_base_initial("in_progress")}),
            )
            .unwrap(),
        ]
    }

    pub(super) fn emit_completed(&mut self) -> Option<Bytes> {
        if self.is_terminal() {
            return None;
        }
        self.phase = ResponsePhase::Completed;
        let completed = self.completed_response();
        Some(
            encode_event(
                "response.completed",
                &json!({"type":"response.completed","response":completed}),
            )
            .unwrap(),
        )
    }

    pub(super) fn emit_incomplete_chat(&mut self, reason: Option<&str>) -> Option<Bytes> {
        if self.is_terminal() {
            return None;
        }
        self.phase = ResponsePhase::Incomplete;
        Some(self.incomplete_chat(reason))
    }

    pub(super) fn emit_failed(&mut self, message: impl Into<String>) -> Option<Bytes> {
        if self.is_terminal() {
            return None;
        }
        self.phase = ResponsePhase::Failed;
        Some(self.failed_event(message))
    }

    /// Close all open Anthropic-style items and emit a single terminal event
    /// (`response.completed` or `response.failed`).
    pub(super) fn finalize_anthropic(
        &mut self,
        image_routes: Option<&ImageRouteRegistry>,
    ) -> Vec<Bytes> {
        if self.is_terminal() {
            return Vec::new();
        }
        let mut events = Vec::new();
        let phase = self.fallback_text_phase();
        events.extend(self.finish_text(phase));
        match self.finish_tools(image_routes) {
            Ok(tool_events) => events.extend(tool_events),
            Err(err) => {
                if let Some(failed) = self.emit_failed(err) {
                    events.push(failed);
                }
                return events;
            }
        }
        if let Err(err) = self.ensure_web_searches_finished() {
            if let Some(failed) = self.emit_failed(err) {
                events.push(failed);
            }
            return events;
        }
        if let Some(completed) = self.emit_completed() {
            events.push(completed);
        }
        events
    }

    /// Close all open Chat/Gemini-style items and emit a single terminal event
    /// (`response.completed` or `response.failed`).
    pub(super) fn finalize_chat_completed(
        &mut self,
        image_routes: Option<&ImageRouteRegistry>,
    ) -> Vec<Bytes> {
        if self.is_terminal() {
            return Vec::new();
        }
        let mut events = Vec::new();
        events.extend(self.finish_chat_reasoning());
        let phase = self.fallback_text_phase();
        events.extend(self.finish_text(phase));
        match self.finish_chat_tools(image_routes) {
            Ok(tool_events) => events.extend(tool_events),
            Err(err) => {
                if let Some(failed) = self.emit_failed(err) {
                    events.push(failed);
                }
                return events;
            }
        }
        if let Some(completed) = self.emit_completed() {
            events.push(completed);
        }
        events
    }

    /// Close open reasoning/text and emit a single `response.incomplete` event.
    pub(super) fn finalize_chat_incomplete(&mut self, reason: &str) -> Vec<Bytes> {
        if self.is_terminal() {
            return Vec::new();
        }
        let mut events = Vec::new();
        events.extend(self.finish_chat_reasoning());
        events.extend(self.finish_text(AssistantMessagePhase::FinalAnswer));
        if let Some(incomplete) = self.emit_incomplete_chat(Some(reason)) {
            events.push(incomplete);
        }
        events
    }

    pub(super) fn response_base(&self, status: &str) -> Value {
        self.response_base_with_output(status, &self.output)
    }

    pub(super) fn response_base_initial(&self, status: &str) -> Value {
        self.response_base_with_output(status, &[])
    }

    fn response_base_with_output(&self, status: &str, output: &[Value]) -> Value {
        let mut response = self.response_metadata.clone();
        response["id"] = Value::String(self.response_id.clone());
        response["object"] = Value::String("response".to_owned());
        response["created_at"] = Value::from(self.created_at);
        response["status"] = Value::String(status.to_owned());
        response["error"] = Value::Null;
        response["incomplete_details"] = Value::Null;
        response["output"] = Value::Array(output.to_vec());
        response["usage"] = Value::Null;
        response
    }

    pub(super) fn completed_response(&self) -> Value {
        if let Some(presence) = &self.attempt_metadata {
            presence.note_usage(
                self.usage.input_reported,
                self.usage.cached_tokens.is_some(),
            );
        }
        let input_tokens = self.usage.input_tokens.unwrap_or(0);
        let output_tokens = self.usage.output_tokens.unwrap_or(0);
        let mut response = self.response_base("completed");
        let mut input_tokens_details =
            json!({"cached_tokens": self.usage.cached_tokens.unwrap_or(0)});
        if let Some(cache_creation) = self
            .usage
            .cache_creation_tokens
            .filter(|tokens| *tokens > 0)
        {
            input_tokens_details["cache_creation_tokens"] = json!(cache_creation);
        }
        response["usage"] = json!({
            "input_tokens": input_tokens,
            "input_tokens_details": input_tokens_details,
            "output_tokens": output_tokens,
            "output_tokens_details": {"reasoning_tokens": self.usage.reasoning_tokens.unwrap_or(0)},
            "total_tokens": input_tokens + output_tokens
        });
        if self.native_messages {
            response["__mixin_native"] = json!({"id": self.native_id, "usage": self.native_usage, "delta": self.native_delta});
        }
        response
    }

    pub(super) fn note_reported_model(&self, model: Option<&str>) {
        if let Some(metadata) = &self.attempt_metadata {
            metadata.note_model(model);
        }
    }

    pub(super) fn note_incomplete(&self) {
        if let Some(metadata) = &self.attempt_metadata {
            metadata.note_incomplete();
        }
    }

    pub(super) fn failed_event(&self, message: impl Into<String>) -> Bytes {
        let message = message.into();
        tracing::warn!(error = %message, "upstream response stream failed");
        let error = json!({"message":message});
        let mut response = self.response_base("failed");
        response["error"] = error.clone();
        encode_event(
            "response.failed",
            &json!({"type":"response.failed","response":response,"error":error}),
        )
        .unwrap()
    }

    fn open_text_events(&mut self, item_id: &str, output_index: usize, text: &str) -> Vec<Bytes> {
        #[derive(serde::Serialize)]
        struct OutputTextDeltaEvent<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            item_id: &'a str,
            output_index: usize,
            content_index: usize,
            delta: &'a str,
        }
        let mut events = vec![
            encode_event(
                "response.output_item.added",
                &json!({"type":"response.output_item.added","output_index":output_index,"item":{"id":item_id,"type":"message","status":"in_progress","role":"assistant","content":[]}}),
            )
            .unwrap(),
            encode_event(
                "response.content_part.added",
                &json!({"type":"response.content_part.added","item_id":item_id,"output_index":output_index,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
            )
            .unwrap(),
        ];
        if !text.is_empty()
            && let Ok(encoded) = encode_event(
                "response.output_text.delta",
                &OutputTextDeltaEvent {
                    kind: "response.output_text.delta",
                    item_id,
                    output_index,
                    content_index: 0,
                    delta: text,
                },
            )
        {
            if text.chars().any(|ch| !ch.is_whitespace()) {
                self.emitted_non_ws_text += 1;
            }
            events.push(encoded);
        }
        events
    }

    pub(super) fn start_text(&mut self) -> Vec<Bytes> {
        if self.current_text.is_some() {
            return Vec::new();
        }
        let output_index = self.output.len();
        let item_id = format!("msg_{}", Uuid::new_v4().simple());
        self.current_text = Some(TextBlock {
            output_index,
            item_id: item_id.clone(),
            text: String::new(),
            annotations: Vec::new(),
        });
        self.open_text_events(&item_id, output_index, "")
    }

    pub(super) fn start_anthropic_text(&mut self, index: u64) -> Vec<Bytes> {
        // Any unresolved candidate from an earlier text block was not directly
        // adjacent to a web_search here, so merge it back into normal text first.
        let events = self.fold_caption_into_text();
        self.open_anthropic_text_index = Some(index);
        // A candidate may only start at the beginning of this upstream text block.
        self.block_start_caption_ok = true;
        events
    }

    pub(super) fn stop_anthropic_text(&mut self, index: u64) {
        if self.open_anthropic_text_index == Some(index) {
            self.open_anthropic_text_index = None;
            self.block_start_caption_ok = false;
        }
    }

    fn is_caption_hold_text(text: &str) -> bool {
        text.len() <= MAX_CAPTION_HOLD_BYTES
            && WEB_SEARCH_CAPTION_PREFIX.starts_with(text.trim_end_matches(char::is_whitespace))
    }

    pub(super) fn fold_caption_into_text(&mut self) -> Vec<Bytes> {
        let Some(candidate) = self.caption_candidate.take() else {
            return Vec::new();
        };
        self.normal_text_delta(&candidate.text)
    }

    fn normal_text_delta(&mut self, delta: &str) -> Vec<Bytes> {
        self.block_start_caption_ok = false;
        #[derive(serde::Serialize)]
        struct OutputTextDeltaEvent<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            item_id: &'a str,
            output_index: usize,
            content_index: usize,
            delta: &'a str,
        }
        let mut events = self.start_text();
        let Some(block) = self.current_text.as_mut() else {
            return events;
        };
        block.text.push_str(delta);
        if let Ok(encoded) = encode_event(
            "response.output_text.delta",
            &OutputTextDeltaEvent {
                kind: "response.output_text.delta",
                item_id: &block.item_id,
                output_index: block.output_index,
                content_index: 0,
                delta,
            },
        ) {
            if delta.chars().any(|ch| !ch.is_whitespace()) {
                self.emitted_non_ws_text += 1;
            }
            events.push(encoded);
        }
        events
    }

    pub(super) fn text_delta(&mut self, delta: &str) -> Vec<Bytes> {
        if self.caption_candidate.is_some() {
            if let Some(candidate) = self.caption_candidate.as_mut() {
                candidate.text.push_str(delta);
            }
            let keep_holding = self
                .caption_candidate
                .as_ref()
                .is_some_and(|candidate| Self::is_caption_hold_text(&candidate.text));
            if keep_holding {
                return Vec::new();
            }
            return self.fold_caption_into_text();
        }
        if self.block_start_caption_ok
            && let Some(block_index) = self.open_anthropic_text_index
            && Self::is_caption_hold_text(delta)
            && !delta.is_empty()
        {
            self.caption_candidate = Some(CaptionCandidate {
                block_index,
                linked_tool_index: None,
                text: delta.to_owned(),
            });
            return Vec::new();
        }
        self.normal_text_delta(delta)
    }

    fn finish_current_text(&mut self, phase: AssistantMessagePhase) -> Vec<Bytes> {
        let Some(block) = self.current_text.take() else {
            return Vec::new();
        };
        let item = json!({
            "id": block.item_id,
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "phase": phase.as_str(),
            "content": [{"type":"output_text","text":block.text,"annotations":block.annotations}]
        });
        self.output.push(item.clone());
        vec![
            encode_event(
                "response.output_text.done",
                &json!({"type":"response.output_text.done","item_id":block.item_id,"output_index":block.output_index,"content_index":0,"text":block.text}),
            )
            .unwrap(),
            encode_event(
                "response.content_part.done",
                &json!({"type":"response.content_part.done","item_id":block.item_id,"output_index":block.output_index,"content_index":0,"part":{"type":"output_text","text":block.text,"annotations":block.annotations}}),
            )
            .unwrap(),
            encode_event(
                "response.output_item.done",
                &json!({"type":"response.output_item.done","output_index":block.output_index,"item":item}),
            )
            .unwrap(),
        ]
    }

    pub(super) fn finish_text(&mut self, phase: AssistantMessagePhase) -> Vec<Bytes> {
        let mut events = self.fold_caption_into_text();
        events.extend(self.finish_current_text(phase));
        events
    }

    pub(super) fn fallback_text_phase(&self) -> AssistantMessagePhase {
        if self.tools.is_empty() && self.pending_web_searches.is_empty() {
            AssistantMessagePhase::FinalAnswer
        } else {
            AssistantMessagePhase::Commentary
        }
    }

    /// OpenAI Chat streams key tool fragments by `index`, but some upstreams
    /// reuse the same index for a later tool call (new `id`). Keep a stable
    /// internal key so arguments from distinct calls are never concatenated.
    pub(super) fn openai_tool_entry(&mut self, index: u64, id: Option<&str>) -> &mut ToolBlock {
        let key = match id {
            Some(id) => {
                if let Some(&key) = self.openai_tool_keys_by_call.get(&(index, id.to_owned())) {
                    key
                } else if let Some(&key) = self.openai_tool_keys_by_index.get(&index) {
                    match self.tools.get(&key).and_then(|block| block.id.as_deref()) {
                        Some(existing) if existing == id => key,
                        // First fragment arrived without an id; adopt it.
                        None => key,
                        // A different tool is reusing this stream index.
                        Some(_) => self.allocate_openai_tool_key(index),
                    }
                } else {
                    self.allocate_openai_tool_key(index)
                }
            }
            None => {
                if let Some(&key) = self.openai_tool_keys_by_index.get(&index) {
                    key
                } else {
                    self.allocate_openai_tool_key(index)
                }
            }
        };

        self.openai_tool_keys_by_index.insert(index, key);
        if let Some(id) = id {
            self.openai_tool_keys_by_call
                .insert((index, id.to_owned()), key);
        }

        let entry = self.tools.entry(key).or_insert_with(|| ToolBlock {
            id: id.map(str::to_owned),
            name: None,
            start_input_json: String::new(),
            delta_input_json: String::new(),
            kind: ToolBlockKind::Function,
        });
        if let Some(id) = id {
            entry.id = Some(id.to_owned());
        }
        entry
    }

    fn allocate_openai_tool_key(&mut self, index: u64) -> u64 {
        let key = if self.tools.contains_key(&index) {
            self.tools.keys().copied().max().map_or(0, |max| max + 1)
        } else {
            index
        };
        self.openai_tool_keys_by_index.insert(index, key);
        key
    }

    pub(super) fn finish_tool(
        &mut self,
        index: u64,
        image_routes: Option<&ImageRouteRegistry>,
    ) -> Result<Vec<Bytes>, String> {
        let block = self
            .tools
            .remove(&index)
            .ok_or_else(|| format!("tool call at index {index} was not started"))?;
        if let ToolBlockKind::WebSearch = block.kind {
            return self.finish_web_search_tool(index, block);
        }
        let id = block
            .id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| format!("tool call at index {index} missing id"))?
            .to_owned();
        let name = block
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| format!("tool call at index {index} missing name"))?
            .to_owned();
        let mut arguments = if block.delta_input_json.trim().is_empty() {
            block.start_input_json.trim().to_owned()
        } else {
            block.delta_input_json.trim().to_owned()
        };
        if arguments.is_empty() {
            arguments = "{}".to_owned();
        }
        let codex_name = self.tool_names.to_codex_name(&name);
        let codex_namespace = self.tool_names.to_codex_namespace(&name);
        if let Some(image_routes) = image_routes
            && codex_namespace == Some("image_gen")
            && codex_name == "imagegen"
        {
            arguments = image_routes.mark_arguments(&arguments)?;
        }
        let output_index = self.output.len();
        let item_id = format!(
            "{}_{}",
            self.tool_names.item_id_prefix(&name),
            Uuid::new_v4().simple()
        );
        let item = self.tool_item(&id, &name, &item_id, &arguments)?;
        self.output.push(item.clone());
        Ok(vec![
            encode_event(
                "response.output_item.added",
                &json!({"type":"response.output_item.added","output_index":output_index,"item":item}),
            )
            .unwrap(),
            encode_event(
                "response.output_item.done",
                &json!({"type":"response.output_item.done","output_index":output_index,"item":item}),
            )
            .unwrap(),
        ])
    }

    pub(super) fn tool_item(
        &self,
        id: &str,
        name: &str,
        item_id: &str,
        arguments: &str,
    ) -> Result<Value, String> {
        let codex_name = self.tool_names.to_codex_name(name).to_owned();
        let codex_namespace = self.tool_names.to_codex_namespace(name).map(str::to_owned);
        let mut item = if self.tool_names.is_custom(name) {
            let parsed_arguments = serde_json::from_str::<Value>(arguments).map_err(|err| {
                format!("custom tool call {id} arguments are not valid JSON: {err}")
            })?;
            let input = parsed_arguments
                .get("input")
                .and_then(Value::as_str)
                .or_else(|| {
                    parsed_arguments
                        .get("input")
                        .and_then(Value::as_object)
                        .and_then(|input| input.get("input"))
                        .and_then(Value::as_str)
                })
                .ok_or_else(|| {
                    format!("custom tool call {id} arguments must contain a string input field")
                })?;
            json!({
                "type": "custom_tool_call",
                "id": item_id,
                "call_id": id,
                "name": codex_name,
                "input": input,
                "status": "completed"
            })
        } else if let Some(execution) = self.tool_names.tool_search_execution(name) {
            let arguments = crate::protocol::convert::client_search_arguments(arguments)
                .map_err(|err| format!("invalid tool_search call {id} arguments: {err}"))?;
            json!({
                "type": "tool_search_call",
                "id": item_id,
                "call_id": id,
                "status": "completed",
                "execution": execution,
                "arguments": arguments
            })
        } else {
            let parsed = serde_json::from_str::<Value>(arguments)
                .map_err(|err| format!("function call {id} arguments are not valid JSON: {err}"))?;
            if !parsed.is_object() {
                return Err(format!(
                    "function call {id} arguments must be a JSON object"
                ));
            }
            let mut item = json!({
                "type": "function_call",
                "id": item_id,
                "call_id": id,
                "name": codex_name,
                "arguments": arguments,
                "status": "completed"
            });
            if let Some(namespace) = codex_namespace {
                item["namespace"] = json!(namespace);
            }
            item
        };
        crate::protocol::convert::collaboration::mark_plaintext_call(&mut item);
        Ok(item)
    }

    pub(super) fn finish_tools(
        &mut self,
        image_routes: Option<&ImageRouteRegistry>,
    ) -> Result<Vec<Bytes>, String> {
        let mut indexes = self.tools.keys().copied().collect::<Vec<_>>();
        indexes.sort_unstable();
        let mut events = Vec::new();
        for index in indexes {
            events.extend(self.finish_tool(index, image_routes)?);
        }
        Ok(events)
    }

    pub(super) fn prepare_web_search_text(&mut self, index: u64, name: Option<&str>) -> Vec<Bytes> {
        if name == Some("web_search") && self.caption_candidate.is_some() {
            if let Some(candidate) = self.caption_candidate.as_mut() {
                candidate.linked_tool_index = Some(index);
            }
            // Hold only the candidate tied to this direct web_search; close any
            // preceding ordinary message at the server_tool_use boundary.
            return self.finish_current_text(AssistantMessagePhase::Commentary);
        }
        self.finish_text(AssistantMessagePhase::Commentary)
    }

    fn finish_skipped_web_search_text(&mut self, tool_index: u64) -> Vec<Bytes> {
        let linked = self.caption_candidate.as_ref().is_some_and(|candidate| {
            candidate.linked_tool_index == Some(tool_index)
                && candidate.text.trim_end_matches(char::is_whitespace) == WEB_SEARCH_CAPTION_PREFIX
        });
        if linked {
            if let Some(candidate) = self.caption_candidate.take() {
                tracing::debug!(
                    block_index = candidate.block_index,
                    "suppressing caption of skipped empty Anthropic web search"
                );
            }
            return self.finish_current_text(AssistantMessagePhase::Commentary);
        }
        self.finish_text(AssistantMessagePhase::Commentary)
    }

    pub(super) fn start_web_search(
        &mut self,
        index: u64,
        id: Option<String>,
        name: Option<String>,
        start_input_json: String,
    ) -> Result<Vec<Bytes>, String> {
        // Baidu OneAPI's Kimi web_search converter omits `id` on aborted empty
        // searches (empty partial_json followed by an empty, id-less result block).
        // Keep the block in `self.tools` so input_json_delta accumulates, and let
        // finish_tool inspect the query. Non-empty upstream ids are kept verbatim.
        let id = id.filter(|id| !id.trim().is_empty());
        if id.is_none() {
            tracing::warn!(
                index,
                "Anthropic web_search server_tool_use omitted id; deferring to query inspection"
            );
        }
        if name.as_deref() != Some("web_search") {
            return Err(format!(
                "unsupported Anthropic server tool: {}",
                name.as_deref().unwrap_or("<missing>")
            ));
        }
        if self.tools.contains_key(&index) {
            return Err(format!("duplicate tool call index: {index}"));
        }
        self.tools.insert(
            index,
            ToolBlock {
                id,
                name,
                start_input_json,
                delta_input_json: String::new(),
                kind: ToolBlockKind::WebSearch,
            },
        );
        Ok(Vec::new())
    }

    fn finish_web_search_tool(
        &mut self,
        tool_index: u64,
        block: ToolBlock,
    ) -> Result<Vec<Bytes>, String> {
        let query = web_search_query(&block.delta_input_json)
            .or_else(|| web_search_query(&block.start_input_json));
        let id = block.id.filter(|id| !id.trim().is_empty());
        let id = match id {
            Some(id) => id,
            None if query.is_none() => {
                // Id-less empty search: skip it without touching upstream-id-keyed
                // maps, and count it so only an exact empty result block lacking
                // tool_use_id can retire it later.
                self.ignored_idless_web_searches += 1;
                return Ok(self.finish_skipped_web_search_text(tool_index));
            }
            None => {
                // Non-empty query without an upstream id gets a unique per-call id
                // that cannot collide with upstream ids or repeat across turns.
                format!("srvtoolu_{}", Uuid::new_v4().simple())
            }
        };
        let Some(query) = query else {
            if !self.ignored_web_searches.insert(id.clone()) {
                return Err(format!("duplicate web_search tool_use id: {id}"));
            }
            return Ok(self.finish_skipped_web_search_text(tool_index));
        };
        let mut events = self.finish_text(AssistantMessagePhase::Commentary);
        let output_index = self.output.len();
        if self
            .pending_web_searches
            .insert(
                id.clone(),
                PendingWebSearch {
                    output_index,
                    query,
                },
            )
            .is_some()
        {
            return Err(format!("duplicate web_search tool_use id: {id}"));
        }
        let item = json!({
            "type":"web_search_call",
            "id":id,
            "status":"in_progress"
        });
        self.output.push(item.clone());
        events.push(
            encode_event(
                "response.output_item.added",
                &json!({"type":"response.output_item.added","output_index":output_index,"item":item}),
            )
            .unwrap(),
        );
        Ok(events)
    }

    pub(super) fn finish_web_search_result(
        &mut self,
        index: u64,
        content_block: &Value,
    ) -> Result<Vec<Bytes>, String> {
        if !self.web_search_result_indexes.insert(index) {
            return Err(format!("duplicate web_search result index: {index}"));
        }
        let is_exact_empty_result = content_block
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        let tool_use_id = match content_block.get("tool_use_id").and_then(Value::as_str) {
            Some(tool_use_id) => tool_use_id.to_owned(),
            None if is_exact_empty_result && self.ignored_idless_web_searches > 0 => {
                // Exact empty-result evidence retires a skipped id-less empty search
                // rather than mis-completing a real pending search that is still
                // waiting for its own result.
                self.ignored_idless_web_searches -= 1;
                self.ignored_web_search_result_indexes.insert(index);
                tracing::warn!(
                    index,
                    "ignoring exact empty result block of skipped id-less web search"
                );
                return Ok(Vec::new());
            }
            None if self.ignored_idless_web_searches > 0 => {
                // Non-empty, error, or malformed results are not evidence of an
                // empty search; with skipped id-less searches still outstanding,
                // ownership is ambiguous so fail explicitly instead of dropping.
                return Err(format!(
                    "web_search result at index {index} without tool_use_id is not an empty result with {} skipped id-less web search(es) pending",
                    self.ignored_idless_web_searches
                ));
            }
            None if self.pending_web_searches.len() == 1 => {
                let tool_use_id = self
                    .pending_web_searches
                    .keys()
                    .next()
                    .expect("one pending web search")
                    .clone();
                tracing::warn!(
                    index,
                    tool_use_id,
                    "inferring omitted web_search tool_use_id from the only pending search"
                );
                tool_use_id
            }
            None => {
                return Err(format!(
                    "web_search result at index {index} missing tool_use_id with {} pending searches",
                    self.pending_web_searches.len()
                ));
            }
        };
        if self.ignored_web_searches.remove(&tool_use_id) {
            self.ignored_web_search_result_indexes.insert(index);
            return Ok(Vec::new());
        }
        let pending = self
            .pending_web_searches
            .remove(&tool_use_id)
            .ok_or_else(|| {
                format!("web_search result references unknown tool_use_id: {tool_use_id}")
            })?;
        let content = content_block
            .get("content")
            .filter(|content| content.is_array() || content.is_object())
            .ok_or_else(|| format!("web_search result at index {index} missing content"))?;
        let failed = content.get("type").and_then(Value::as_str)
            == Some("web_search_tool_result_error")
            || content.as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("type").and_then(Value::as_str) == Some("web_search_tool_result_error")
                })
            });
        let item = json!({
            "type":"web_search_call",
            "id":tool_use_id,
            "status":if failed { "failed" } else { "completed" },
            "action":{"type":"search","query":pending.query}
        });
        let slot = self.output.get_mut(pending.output_index).ok_or_else(|| {
            format!(
                "web_search result output index is missing: {}",
                pending.output_index
            )
        })?;
        *slot = item.clone();
        Ok(vec![
            encode_event(
                "response.output_item.done",
                &json!({"type":"response.output_item.done","output_index":pending.output_index,"item":item}),
            )
            .unwrap(),
        ])
    }

    pub(super) fn ensure_web_searches_finished(&self) -> Result<(), String> {
        if self.pending_web_searches.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "Anthropic stream ended before {} web_search result block(s)",
                self.pending_web_searches.len()
            ))
        }
    }
}

fn web_search_query(arguments: &str) -> Option<String> {
    let arguments = serde_json::from_str::<Value>(arguments.trim()).ok()?;
    arguments
        .get("query")
        .or_else(|| arguments.pointer("/action/query"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .map(str::to_owned)
}

fn build_response_metadata(request: &Value) -> Value {
    const RESPONSE_FIELDS: &[&str] = &[
        "instructions",
        "max_output_tokens",
        "model",
        "parallel_tool_calls",
        "previous_response_id",
        "reasoning",
        "store",
        "temperature",
        "text",
        "tool_choice",
        "tools",
        "top_p",
        "truncation",
        "user",
        "metadata",
    ];
    let mut metadata = json!({
        "instructions": Value::Null,
        "max_output_tokens": Value::Null,
        "model": Value::Null,
        "parallel_tool_calls": json!(true),
        "previous_response_id": Value::Null,
        "reasoning": Value::Null,
        "store": json!(false),
        "temperature": Value::Null,
        "text": json!({"format": {"type": "text"}}),
        "tool_choice": json!("auto"),
        "tools": json!([]),
        "top_p": Value::Null,
        "truncation": Value::Null,
        "user": Value::Null,
        "metadata": json!({}),
    });
    for field in RESPONSE_FIELDS {
        if let Some(value) = request.get(field) {
            metadata[field] = value.clone();
        }
    }
    metadata
}
