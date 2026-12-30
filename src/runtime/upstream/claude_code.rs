//! Claude Code subscription transport.
//!
//! Requests run through the signed-in official `claude` CLI using the built-in
//! PTY/ConPTY adapter, with no print-mode fallback or external gateway.
//! The CLI owns authentication and request identity; the caller owns the system
//! prompt, tools and generation limits. Its tools reach the CLI as one loopback MCP
//! server. Each client thread keeps one CLI process: a tool call ends the
//! outer response while the CLI waits inside the MCP call, and the next
//! request's tool results answer that call so the same process continues.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::platform::claude_interactive::{InteractiveChild, InteractiveInput};
use anyhow::Context;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::{AnthropicByteStream, UpstreamAccess};
use crate::anthropic::{ContentBlock, Message, MessageRequest};
use crate::error::GatewayError;
use crate::provider::ProviderRuntime;
use crate::provider::claude_code::{CLI_NAME, INHERITED_ENV, TOKEN_ENV};

const MCP_SERVER: &str = "mixin";
const MCP_PREFIX: &str = "mcp__mixin__";
const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
/// Tool names the Messages API accepts, prefix included.
const MAX_TOOL_NAME: usize = 64;
const MAX_IDLE_SESSIONS: usize = 4;
const IDLE_TTL: Duration = Duration::from_secs(20 * 60);
/// How long an MCP call waits for its tool_use block to be parsed when it
/// arrives without Claude Code's tool-use id.
const ANNOUNCE_WAIT: Duration = Duration::from_secs(5);
const EVENT_QUEUE: usize = 512;
/// The CLI waits on the outer agent's tool execution, which includes user
/// approval; its default MCP timeout would abort long commands.
const MCP_TOOL_TIMEOUT_MS: &str = "86400000";
/// Codex already truncates tool output; keep Claude Code from truncating it
/// again at its lower default.
const MAX_MCP_OUTPUT_TOKENS: &str = "100000";
const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const CONTINUE_PROMPT: &str = "Continue from where the conversation above left off.";

/// Tool desks of the running processes, keyed by their MCP URL token.
type Desks = Arc<Mutex<HashMap<String, Arc<ToolDesk>>>>;

/// Live CLI processes keyed by client thread, plus the shared MCP bridge.
#[derive(Default)]
pub(crate) struct ClaudeCodeSessions {
    idle: tokio::sync::Mutex<HashMap<(String, String), Session>>,
    bridge: Arc<tokio::sync::OnceCell<Bridge>>,
}

#[derive(Clone)]
pub(super) struct Bridge {
    port: u16,
    desks: Desks,
}

/// Registration for a CLI that executes the caller's tools live: the MCP
/// handler waits inside `tools/call` until the client's next request returns
/// the tool result. Caller: the personal Antigravity session table.
pub(super) struct LiveTools {
    port: u16,
    token: String,
    desks: Desks,
    desk: Arc<ToolDesk>,
}

impl LiveTools {
    pub(super) fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp/{}", self.port, self.token)
    }

    /// Announce one model tool call so its MCP request can be paired with it.
    pub(super) fn announce(&self, id: String, name: String, input: Value) {
        self.desk.announce(id, name, input);
    }

    /// Ids of announced calls that still wait for the client's result.
    pub(super) fn pending(&self) -> Vec<String> {
        self.desk.pending()
    }

    /// Stage the whole batch before reserving a device request. A closed
    /// receiver forces a cold start; no sibling can release its HTTP reply
    /// until the reservation succeeds. Early results wait on the same gate.
    pub(super) fn stage(
        &self,
        results: Vec<(String, Value)>,
    ) -> Option<(watch::Sender<bool>, &CancellationToken)> {
        let interrupted = self.desk.interrupted.as_ref()?;
        if interrupted.is_cancelled() {
            return None;
        }
        let (release, admission) = watch::channel(false);
        self.desk
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .admission = Some(admission);
        if !self.desk.deliver(results) || interrupted.is_cancelled() {
            return None;
        }
        Some((release, interrupted))
    }
}

impl Drop for LiveTools {
    fn drop(&mut self) {
        if let Some(interrupted) = &self.desk.interrupted {
            interrupted.cancel();
        }
        {
            let mut state = self
                .desk
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.waiters.clear();
            state.results.clear();
        }
        self.desks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.token);
    }
}

impl Bridge {
    /// Register MCP `tools/list` items for a live CLI process.
    pub(super) fn register_live_tools(
        &self,
        tools: &[Value],
        server_name: &'static str,
    ) -> anyhow::Result<LiveTools> {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let desk = Arc::new(ToolDesk {
            tools: tools.to_vec(),
            server_name,
            interrupted: Some(CancellationToken::new()),
            ..Default::default()
        });
        self.desks
            .lock()
            .map_err(|_| anyhow::anyhow!("CLI tool bridge lock failed"))?
            .insert(token.clone(), desk.clone());
        Ok(LiveTools {
            port: self.port,
            token,
            desks: self.desks.clone(),
            desk,
        })
    }
}

/// Tools one CLI process sees, and the rendezvous between its MCP calls and
/// the tool results that arrive with the client's next request.
#[derive(Default)]
struct ToolDesk {
    tools: Vec<Value>,
    /// Name reported in MCP `initialize`; never a product name.
    server_name: &'static str,
    client_names: HashMap<String, String>,
    state: Mutex<DeskState>,
    announced: Notify,
    /// Only live AGY processes can advance independently on tool cancellation.
    interrupted: Option<CancellationToken>,
}

#[derive(Default)]
struct DeskState {
    /// tool_use blocks the model emitted, in order: (id, MCP name, input).
    announced: VecDeque<(String, String, Value)>,
    /// Ids the CLI is or will be waiting on.
    pending: Vec<String>,
    results: HashMap<String, Value>,
    waiters: HashMap<String, oneshot::Sender<Value>>,
    /// JSON-RPC ids exist before the CLI writes the corresponding planner row.
    requests: HashSet<Value>,
    admission: Option<watch::Receiver<bool>>,
}

struct Session {
    _child: InteractiveChild,
    stdin: InteractiveInput,
    events: mpsc::Receiver<Value>,
    desk: Arc<ToolDesk>,
    token: String,
    desks: Desks,
    fingerprint: u64,
    seen_messages: usize,
    last_used: Instant,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Drop result senders too: a disconnected CLI must not leave MCP
        // requests holding this desk alive indefinitely.
        {
            let mut state = self
                .desk
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.waiters.clear();
            state.results.clear();
        }
        self.desks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.token);
    }
}

enum Step {
    /// Answer the waiting MCP calls, then optionally queue new user input.
    Resume(Vec<(String, Value)>, Option<Vec<Value>>),
    NewTurn(Vec<Value>),
}

impl UpstreamAccess {
    pub(crate) async fn send_claude_code(
        &self,
        provider: &ProviderRuntime,
        request: &MessageRequest,
        thread: Option<&str>,
    ) -> Result<AnthropicByteStream, GatewayError> {
        if crate::provider::claude_code::uses_isolated_profile(provider.id())
            && provider.definition().auth.api_key.trim().is_empty()
            && !crate::platform::oauth::claude_code_isolated_login_exists(provider.id())
        {
            return Err(GatewayError::Upstream(format!(
                "Claude Code provider `{}` is not signed in; authorize it before sending requests",
                provider.id()
            )));
        }
        // The CLI supplies allowance headers on replies only. Reuse the
        // account and reset checks from `quota` before resuming a live turn.
        let id = provider.id().to_owned();
        let token = provider.definition().auth.api_key.clone();
        if tokio::task::spawn_blocking(move || {
            crate::provider::claude_code::quota_reserved(&id, &token, super::subscription::REFRESH)
        })
        .await
        .map_err(anyhow::Error::from)?
        {
            return Err(super::subscription::exhausted());
        }
        let sessions = self.claude_code.clone();
        let bridge = sessions.bridge().await?;
        let fingerprint = request_fingerprint(request);
        let thread = thread.map(|thread| (provider.id().to_owned(), thread.to_owned()));
        let reused = match &thread {
            Some(thread) => sessions.take(thread).await,
            None => None,
        };
        let planned = reused.and_then(|session| {
            let step = plan_step(&session, request, fingerprint)?;
            Some((session, step))
        });
        tracing::debug!(
            provider_id = provider.id(),
            model = %request.model,
            reused = planned.is_some(),
            "interactive Claude Code request"
        );
        let (mut session, step) = match planned {
            Some(planned) => planned,
            None => {
                let (history, latest) = opening(&request.messages);
                let session =
                    spawn_session(provider, request, &bridge, fingerprint, history).await?;
                (session, Step::NewTurn(latest))
            }
        };
        self.charge_send(None).await?;
        match step {
            Step::Resume(results, extra) => {
                session.desk.deliver(results);
                if let Some(content) = extra {
                    write_user(&mut session.stdin, content).await?;
                }
            }
            Step::NewTurn(content) => write_user(&mut session.stdin, content).await?,
        }
        session.seen_messages = request.messages.len();
        Ok(Box::pin(async_stream::stream! {
            let mut stop_reason = None::<String>;
            let mut started = false;
            loop {
                let Some(mut event) = session.events.recv().await else {
                    yield Ok(error_event("Claude Code exited before finishing the response"));
                    return;
                };
                if !event.get("parent_tool_use_id").is_none_or(Value::is_null) {
                    continue;
                }
                match event.get("type").and_then(Value::as_str) {
                    Some("stream_event") => {
                        let mut inner = event["event"].take();
                        let kind = inner.get("type").and_then(Value::as_str).unwrap_or_default().to_owned();
                        match kind.as_str() {
                            "message_start" => started = true,
                            "content_block_start" => session.desk.rename_block(&mut inner),
                            "message_delta" => {
                                stop_reason = inner["delta"]["stop_reason"].as_str().map(str::to_owned);
                            }
                            _ => {}
                        }
                        let encoded = crate::protocol::sse::encode_raw_event(&kind, &inner.to_string());
                        if kind != "message_stop" {
                            yield Ok(encoded);
                            continue;
                        }
                        // Consumers stop reading at message_stop, so the
                        // process is parked before that event goes out. On a
                        // tool call the CLI now blocks in the MCP calls and
                        // the next request carries their results; otherwise
                        // its turn ends with a result event first.
                        let healthy = stop_reason.as_deref() == Some("tool_use")
                            || turn_succeeded(&mut session.events).await;
                        if healthy && let Some(thread) = thread {
                            sessions.put(thread, session).await;
                        }
                        yield Ok(encoded);
                        return;
                    }
                    Some("assistant") if !started => {
                        if let Some(error) = event.get("error").and_then(Value::as_str) {
                            let text = assistant_text(&event).unwrap_or_else(|| error.to_owned());
                            yield Ok(error_event(&format!("Claude Code request failed: {text}")));
                            return;
                        }
                    }
                    Some("result") => {
                        let text = event["result"].as_str().unwrap_or("no response").to_owned();
                        yield Ok(error_event(&format!("Claude Code request failed: {text}")));
                        return;
                    }
                    _ => {}
                }
            }
        }))
    }
}

impl ClaudeCodeSessions {
    pub(super) fn without_idle_sessions(&self) -> Self {
        Self {
            bridge: self.bridge.clone(),
            ..Default::default()
        }
    }

    pub(super) async fn bridge(&self) -> Result<Bridge, GatewayError> {
        let bridge = self
            .bridge
            .get_or_try_init(|| async {
                let desks: Desks = Arc::default();
                let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                    .await
                    .context("bind the local CLI tool bridge")?;
                let port = listener.local_addr()?.port();
                let app = Router::new()
                    .route("/mcp/{token}", post(mcp_call))
                    .with_state(desks.clone());
                tokio::spawn(async move {
                    if let Err(error) = axum::serve(listener, app).await {
                        tracing::error!(error = %error, "local CLI tool bridge stopped");
                    }
                });
                Ok::<_, anyhow::Error>(Bridge { port, desks })
            })
            .await?;
        Ok(bridge.clone())
    }

    async fn take(&self, thread: &(String, String)) -> Option<Session> {
        self.idle.lock().await.remove(thread)
    }

    async fn put(&self, thread: (String, String), mut session: Session) {
        session.last_used = Instant::now();
        let mut idle = self.idle.lock().await;
        idle.retain(|_, session| session.last_used.elapsed() < IDLE_TTL);
        while idle.len() >= MAX_IDLE_SESSIONS {
            let Some(oldest) = idle
                .iter()
                .min_by_key(|(_, session)| session.last_used)
                .map(|(thread, _)| thread.clone())
            else {
                break;
            };
            idle.remove(&oldest);
        }
        idle.insert(thread, session);
    }
}

impl ToolDesk {
    fn new(tools: &[Value]) -> Self {
        let mut desk = Self::default();
        for tool in tools {
            // Server tools (web search and similar) have no client executor.
            if tool
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind != "custom")
            {
                continue;
            }
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let mcp_name = mcp_tool_name(name);
            desk.client_names.insert(mcp_name.clone(), name.to_owned());
            desk.tools.push(json!({
                "name": mcp_name,
                "description": tool.get("description").cloned().unwrap_or_else(|| json!("")),
                "inputSchema": tool
                    .get("input_schema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"})),
            }));
        }
        desk
    }

    fn rename_block(&self, event: &mut Value) {
        let block = &mut event["content_block"];
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            return;
        }
        let Some(name) = block.get("name").and_then(Value::as_str) else {
            return;
        };
        let short = name.strip_prefix(MCP_PREFIX).unwrap_or(name);
        if let Some(client) = self.client_names.get(short) {
            block["name"] = Value::String(client.clone());
        }
    }

    fn announce(&self, id: String, name: String, input: Value) {
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.pending.push(id.clone());
            state.announced.push_back((id, name, input));
        }
        self.announced.notify_waiters();
    }

    fn pending(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .clone()
    }

    fn deliver(&self, results: Vec<(String, Value)>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut delivered = true;
        for (id, result) in results {
            state.pending.retain(|pending| pending != &id);
            match state.waiters.remove(&id) {
                Some(waiter) => {
                    delivered &= waiter.send(result).is_ok();
                }
                None => {
                    // The client can finish before the CLI posts tools/call.
                    state.results.insert(id, result);
                }
            }
        }
        delivered
    }

    /// Resolve which tool_use block an MCP call executes and wait for its
    /// result from the client.
    async fn call(&self, name: &str, arguments: &Value, use_id: Option<&str>) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + ANNOUNCE_WAIT;
        let id = loop {
            let notified = self.announced.notified();
            {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                let position =
                    state
                        .announced
                        .iter()
                        .position(|(id, announced, input)| match use_id {
                            Some(use_id) => id == use_id,
                            None => announced == name && input == arguments,
                        });
                if let Some(position) = position {
                    break state.announced.remove(position).map(|(id, _, _)| id)?;
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                // Without a matching block the id from the CLI is still the
                // best key for the client's result.
                break use_id?.to_owned();
            }
        };
        let receiver = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(result) = state.results.remove(&id) {
                return Some(result);
            }
            let (sender, receiver) = oneshot::channel();
            state.waiters.insert(id, sender);
            receiver
        };
        receiver.await.ok()
    }
}

fn is_context_note(block: &Value) -> bool {
    block["text"]
        .as_str()
        .is_some_and(|text| text.trim_start().starts_with("<context_state>"))
}

/// Decide how a live process continues with this request, or `None` when
/// the client history no longer matches it and a fresh process is needed.
fn plan_step(session: &Session, request: &MessageRequest, fingerprint: u64) -> Option<Step> {
    if session.fingerprint != fingerprint || request.messages.len() <= session.seen_messages {
        return None;
    }
    let trailing = request
        .messages
        .iter()
        .rev()
        .take_while(|message| message.role == "user")
        .collect::<Vec<_>>();
    let mut results = HashMap::new();
    let mut extra = Vec::new();
    for message in trailing.iter().rev() {
        for block in &message.content {
            match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                } => {
                    results.insert(tool_use_id.clone(), mcp_result(content));
                }
                ContentBlock::Text { .. } | ContentBlock::Image { .. } => {
                    extra.push(serde_json::to_value(block).ok()?);
                }
                _ => {}
            }
        }
    }
    // The gateway appends its own `<context_state>` note after tool results. It
    // is bookkeeping for the gateway, not user input: pasting it alone would
    // start a turn that answers the note and shifts every later reply.
    if extra.iter().all(is_context_note) {
        extra.clear();
    }
    let pending = session.desk.pending();
    if pending.is_empty() {
        return (results.is_empty() && !extra.is_empty()).then_some(Step::NewTurn(extra));
    }
    if !pending.iter().all(|id| results.contains_key(id)) {
        return None;
    }
    let results = pending
        .into_iter()
        .filter_map(|id| results.remove(&id).map(|result| (id, result)))
        .collect();
    Some(Step::Resume(results, (!extra.is_empty()).then_some(extra)))
}

async fn spawn_session(
    provider: &ProviderRuntime,
    request: &MessageRequest,
    bridge: &Bridge,
    fingerprint: u64,
    history: Vec<Value>,
) -> Result<Session, GatewayError> {
    let program = crate::platform::agent_cli::find_command(CLI_NAME)
        .context("Claude Code CLI `claude` was not found; install it and sign in")?;
    let account_token = provider.definition().auth.api_key.trim();
    let has_account_token = !account_token.is_empty();
    let account_config_dir = if crate::provider::claude_code::uses_isolated_profile(provider.id()) {
        let path = crate::platform::oauth::claude_code_account_config_dir(provider.id());
        crate::platform::ensure_owner_only_dir(&path)
            .context("create the isolated Claude Code account profile")?;
        crate::platform::oauth::ensure_claude_code_onboarding(&path)
            .context("finish onboarding for the isolated Claude Code account profile")?;
        Some(path)
    } else {
        None
    };
    let token = uuid::Uuid::new_v4().simple().to_string();
    let desk = Arc::new(ToolDesk::new(&request.tools));
    let mcp_config = json!({
        "mcpServers": {
            MCP_SERVER: {
                "type": "http",
                "url": format!("http://127.0.0.1:{}/mcp/{token}", bridge.port),
            }
        }
    });
    let workdir = std::env::temp_dir().join("codex-mixin-claude-code");
    crate::platform::ensure_owner_only_dir(&workdir)
        .context("create the Claude Code working directory")?;
    let mut command = tokio::process::Command::from(crate::platform::launcher_command(&program));
    // Keep native auth and launcher paths, but not an enclosing agent's
    // prompts, provider selection or generation overrides.
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if (text.starts_with("CLAUDE_") || text.starts_with("ANTHROPIC_"))
            && text != "CLAUDE_CONFIG_DIR"
            && text != "CLAUDE_CODE_GIT_BASH_PATH"
            && (text != TOKEN_ENV || account_config_dir.is_some() || has_account_token)
        {
            command.env_remove(name);
        }
    }
    for name in INHERITED_ENV {
        command.env_remove(name);
    }
    command
        .args([
            "--model",
            &request.model,
            "--tools",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            &mcp_config.to_string(),
            "--allowedTools",
            &format!("mcp__{MCP_SERVER}"),
            "--setting-sources",
            "",
            "--disable-slash-commands",
            // Safe mode would keep OAuth but also drop --mcp-config, leaving the
            // model without tools; --strict-mcp-config and empty setting sources
            // already isolate the process from user customizations.
            "--no-chrome",
            "--settings",
            r#"{"disableAllHooks":true,"autoMemoryEnabled":false,"autoCompactEnabled":false,"promptSuggestionEnabled":false}"#,
            "--system-prompt",
            // An empty string falls back to the CLI's default coding prompt.
            &system_text(request).unwrap_or_else(|| " ".to_owned()),
            "--thinking-display",
            request
                .thinking
                .as_ref()
                .and_then(|thinking| thinking["display"].as_str())
                .unwrap_or("summarized"),
        ])
        .current_dir(&workdir)
        .env_remove("NODE_OPTIONS")
        .env_remove("MAX_THINKING_TOKENS")
        .env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", request.max_tokens.to_string())
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("CLAUDE_CODE_DISABLE_ATTACHMENTS", "1")
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        .env("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1")
        .env("DISABLE_AUTO_COMPACT", "1")
        .env("MCP_TOOL_TIMEOUT", MCP_TOOL_TIMEOUT_MS)
        .env("MAX_MCP_OUTPUT_TOKENS", MAX_MCP_OUTPUT_TOKENS)
        // The first message names the session through an uncached request to
        // the session model carrying the whole message; a replayed transcript
        // would pay for itself twice.
        .env("CLAUDE_CODE_DISABLE_TERMINAL_TITLE", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(path) = account_config_dir.as_ref() {
        command.env("CLAUDE_CONFIG_DIR", path);
    }
    match request
        .thinking
        .as_ref()
        .and_then(|thinking| thinking["type"].as_str())
    {
        Some("disabled") | None => {
            // The API/converters omit thinking when the caller turns it off;
            // leaving this unspecified would re-enable the CLI's default.
            command.args(["--thinking", "disabled"]);
        }
        Some("adaptive") => {
            command.args(["--thinking", "adaptive"]);
        }
        Some("enabled") => {
            if let Some(budget) = request
                .thinking
                .as_ref()
                .and_then(|thinking| thinking["budget_tokens"].as_u64())
            {
                command.env("MAX_THINKING_TOKENS", budget.to_string());
            } else {
                command.args(["--thinking", "enabled"]);
            }
        }
        _ => {}
    }
    if let Some(effort) = request_effort(request) {
        command.args(["--effort", effort]);
    }
    if !account_token.is_empty() {
        command.env(TOKEN_ENV, account_token);
    }
    crate::platform::prepare_background_tokio_command(&mut command);
    let account_token = account_token.to_owned();
    let ((child, stdin, mut source), owner) = tokio::task::spawn_blocking(move || {
        // Bind observations to the account used to launch this child, even if
        // the user signs into another profile before a reply arrives.
        let owner = crate::provider::local_oauth::claude_allowance_owner(
            account_config_dir.as_deref(),
            &account_token,
        );
        crate::platform::claude_interactive::spawn(command.as_std(), &history)
            .map(|worker| (worker, owner))
    })
    .await
    .context("start interactive Claude worker")??;
    let (sender, events) = mpsc::channel(EVENT_QUEUE);
    let tool_desk = desk.clone();
    let (record_limits, writer) =
        crate::provider::claude_code::allowance_recorder(provider.id().to_owned(), owner);
    tokio::spawn(async move {
        let forward = async move {
            let mut blocks = HashMap::new();
            loop {
                let event = tokio::select! {
                    _ = sender.closed() => break,
                    event = source.recv() => match event {
                        Some(event) => event,
                        None => break,
                    },
                };
                if event["type"] == "rate_limits" {
                    record_limits(&event["headers"]);
                    continue;
                }
                if event["type"] == "stream_event" {
                    track_tool_block(&event["event"], &mut blocks, &tool_desk);
                }
                if sender.send(event).await.is_err() {
                    break;
                }
            }
        };
        tokio::join!(forward, writer);
    });
    bridge
        .desks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(token.clone(), desk.clone());
    Ok(Session {
        _child: child,
        stdin,
        events,
        desk,
        token,
        desks: bridge.desks.clone(),
        fingerprint,
        seen_messages: 0,
        last_used: Instant::now(),
    })
}

fn track_tool_block(
    event: &Value,
    blocks: &mut HashMap<u64, (String, String, String)>,
    desk: &ToolDesk,
) {
    let index = event["index"].as_u64().unwrap_or_default();
    match event["type"].as_str() {
        Some("content_block_start") if event["content_block"]["type"] == "tool_use" => {
            let block = &event["content_block"];
            let name = block["name"].as_str().unwrap_or_default();
            blocks.insert(
                index,
                (
                    block["id"].as_str().unwrap_or_default().to_owned(),
                    name.strip_prefix(MCP_PREFIX).unwrap_or(name).to_owned(),
                    String::new(),
                ),
            );
        }
        Some("content_block_delta") => {
            if let Some((_, _, input)) = blocks.get_mut(&index)
                && let Some(part) = event["delta"]["partial_json"].as_str()
            {
                input.push_str(part);
            }
        }
        Some("content_block_stop") => {
            if let Some((id, name, input)) = blocks.remove(&index) {
                let input = if input.trim().is_empty() {
                    json!({})
                } else {
                    match serde_json::from_str(&input) {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            tracing::warn!(
                                tool = %name,
                                error = %error,
                                "invalid tool_use partial_json from Claude Code stream"
                            );
                            Value::Null
                        }
                    }
                };
                desk.announce(id, name, input);
            }
        }
        _ => {}
    }
}

async fn mcp_call(
    State(desks): State<Desks>,
    Path(token): Path<String>,
    _headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    let desk = desks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&token)
        .cloned();
    let Some(desk) = desk else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let params = &message["params"];
    let Some(id) = message.get("id").cloned() else {
        if message["method"] == "notifications/cancelled"
            && let Some(interrupted) = &desk.interrupted
            && let Some(request) = params.get("requestId")
            && desk
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .requests
                .contains(request)
        {
            interrupted.cancel();
        }
        // Notifications need no reply.
        return StatusCode::ACCEPTED.into_response();
    };
    let result = match message["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or(MCP_PROTOCOL_VERSION),
            "capabilities": {"tools": {}},
            "serverInfo": {
                "name": if desk.server_name.is_empty() { "codex-mixin" } else { desk.server_name },
                "version": env!("CARGO_PKG_VERSION"),
            },
        }),
        Some("ping") => json!({}),
        Some("server/discover") => json!({}),
        Some("tools/list") => json!({"tools": desk.tools}),
        Some("tools/call") => {
            let name = params["name"].as_str().unwrap_or_default();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let use_id = params["_meta"]["claudecode/toolUseId"].as_str();
            let result = if let Some(interrupted) = &desk.interrupted {
                // The HTTP request can disappear before announce() has even
                // supplied a tool id. Track it from the first poll until reply.
                if !desk
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .requests
                    .insert(id.clone())
                {
                    return Json(json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": {"code": -32600, "message": "Duplicate active request id"},
                    }))
                    .into_response();
                }
                let guard = interrupted.drop_guard_ref();
                tracing::debug!("registered live MCP tool request");
                let reply = tokio::select! {
                    biased;
                    () = interrupted.cancelled() => None,
                    result = async {
                        let output = desk.call(name, &arguments, use_id).await?;
                        let mut admission = desk.state.lock().unwrap_or_else(PoisonError::into_inner)
                            .admission.clone()?;
                        admission.wait_for(|ready| *ready).await.ok()?;
                        Some(output)
                    } => result,
                };
                desk.state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .requests
                    .remove(&id);
                if interrupted.is_cancelled() {
                    // No JSON-RPC reply for a cancelled operation.
                    return StatusCode::ACCEPTED.into_response();
                }
                if reply.is_some() {
                    guard.disarm();
                }
                reply
            } else {
                desk.call(name, &arguments, use_id).await
            };
            match result {
                Some(result) => result,
                None => {
                    return Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32000, "message": "the client did not return this tool result"},
                    }))
                    .into_response();
                }
            }
        }
        _ => {
            return Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "method not found"},
            }))
            .into_response();
        }
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

async fn write_user(stdin: &mut InteractiveInput, content: Vec<Value>) -> Result<(), GatewayError> {
    stdin
        .send(content)
        .await
        .context("send the message to interactive Claude")?;
    Ok(())
}

/// Split a fresh process's request into the history it resumes from, as
/// Messages API messages in Claude Code's own tool naming, and the latest user
/// input it receives through the terminal.
fn opening(messages: &[Message]) -> (Vec<Value>, Vec<Value>) {
    // The host may append a note (the context state) after the user's own
    // message, so the latest input is every trailing plain user message, not
    // just the last one; otherwise the real request would be buried in history.
    let is_plain_user = |message: &Message| {
        message.role == "user"
            && !message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
    };
    let split = messages.len()
        - messages
            .iter()
            .rev()
            .take_while(|message| is_plain_user(message))
            .count();
    let (history, latest) = messages.split_at(split);
    let history = history.iter().filter_map(history_message).collect();
    let mut content = Vec::new();
    content.extend(
        latest
            .iter()
            .flat_map(|message| &message.content)
            .filter(|block| {
                matches!(
                    block,
                    ContentBlock::Text { .. } | ContentBlock::Image { .. }
                )
            })
            .filter_map(|block| {
                serde_json::to_value(block)
                    .inspect_err(|error| {
                        tracing::warn!(error = %error, "cannot serialize Claude Code input block");
                    })
                    .ok()
            }),
    );
    if content.is_empty() {
        content.push(json!({"type": "text", "text": CONTINUE_PROMPT}));
    }
    (history, content)
}

/// One history message as the live process would have recorded it: tools under
/// their MCP names and results as MCP content. Context notes that rode alone
/// with tool results never reached the process. Thinking is dropped: a
/// signature from another model or account would fail the resumed request.
fn history_message(message: &Message) -> Option<Value> {
    let only_notes = message.content.iter().all(|block| match block {
        ContentBlock::Text { .. } => is_context_note(&json!(block)),
        ContentBlock::Image { .. } => false,
        _ => true,
    });
    let content = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } if text.is_empty() => None,
            ContentBlock::Text { .. } if only_notes => None,
            ContentBlock::Text { .. } | ContentBlock::Image { .. } => serde_json::to_value(block)
                .inspect_err(|error| {
                    tracing::warn!(error = %error, "cannot serialize Claude Code history block");
                })
                .ok(),
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => None,
            ContentBlock::ToolUse { id, name, input } => Some(json!({
                "type": "tool_use",
                "id": id,
                "name": format!("{MCP_PREFIX}{}", mcp_tool_name(name)),
                "input": input,
            })),
            ContentBlock::ToolResult {
                tool_use_id,
                content,
            } => {
                let parts = mcp_result(content)["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|part| match part["type"].as_str() {
                        Some("image") => json!({
                            "type": "image",
                            "source": {"type": "base64", "media_type": part["mimeType"], "data": part["data"]},
                        }),
                        _ => json!({"type": "text", "text": part["text"]}),
                    })
                    .collect::<Vec<_>>();
                Some(json!({"type": "tool_result", "tool_use_id": tool_use_id, "content": parts}))
            }
        })
        .collect::<Vec<_>>();
    (!content.is_empty()).then(|| json!({"role": message.role, "content": content}))
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part["type"].as_str() {
                Some("text") => part["text"].as_str().unwrap_or_default().to_owned(),
                Some("image") => "(image)".to_owned(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

fn mcp_result(content: &Value) -> Value {
    let parts = match content {
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part["type"].as_str() {
                Some("image") if part["source"]["type"] == "base64" => json!({
                    "type": "image",
                    "data": part["source"]["data"],
                    "mimeType": part["source"]["media_type"],
                }),
                Some("text") => json!({"type": "text", "text": part["text"]}),
                _ => {
                    json!({"type": "text", "text": result_text(&Value::Array(vec![part.clone()]))})
                }
            })
            .collect(),
        other => vec![json!({"type": "text", "text": result_text(other)})],
    };
    json!({"content": parts, "isError": false})
}

fn mcp_tool_name(name: &str) -> String {
    let limit = MAX_TOOL_NAME - MCP_PREFIX.len();
    if name.len() <= limit {
        return name.to_owned();
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, name.as_bytes());
    let suffix = digest.as_ref()[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let keep = name
        .char_indices()
        .map(|(index, _)| index)
        .take_while(|index| *index < limit - suffix.len())
        .last()
        .unwrap_or_default();
    format!("{}_{suffix}", &name[..keep])
}

fn system_text(request: &MessageRequest) -> Option<String> {
    let text = request
        .system
        .iter()
        .flatten()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.trim().is_empty()).then_some(text)
}

fn request_effort(request: &MessageRequest) -> Option<&'static str> {
    let effort = request.output_config.as_ref()?.get("effort")?.as_str()?;
    EFFORT_LEVELS.into_iter().find(|level| *level == effort)
}

/// What a running process was started with; any change needs a new one.
fn request_fingerprint(request: &MessageRequest) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    request.model.hash(&mut hasher);
    request.max_tokens.hash(&mut hasher);
    request
        .thinking
        .as_ref()
        .map(Value::to_string)
        .hash(&mut hasher);
    system_text(request).hash(&mut hasher);
    request_effort(request).hash(&mut hasher);
    for tool in &request.tools {
        tool.to_string().hash(&mut hasher);
    }
    hasher.finish()
}

/// Read the rest of a finished turn up to its result event.
async fn turn_succeeded(events: &mut mpsc::Receiver<Value>) -> bool {
    while let Some(event) = events.recv().await {
        if event.get("type").and_then(Value::as_str) == Some("result")
            && event.get("parent_tool_use_id").is_none_or(Value::is_null)
        {
            return event.get("is_error").and_then(Value::as_bool) != Some(true);
        }
    }
    false
}

fn assistant_text(event: &Value) -> Option<String> {
    event["message"]["content"]
        .as_array()?
        .iter()
        .find_map(|block| block["text"].as_str().map(str::to_owned))
}

fn error_event(message: &str) -> Bytes {
    let payload = json!({"type": "error", "error": {"type": "api_error", "message": message}});
    crate::protocol::sse::encode_raw_event("error", &payload.to_string())
}
