//! Resident AGY terminal sessions keyed by client thread.
//!
//! Each session owns one terminal UI process, its isolated conversation
//! store, and the loopback MCP desk that carries the caller's tools. A turn
//! is read from the store while the CLI writes it. When the model calls a
//! client tool, the response ends with that functionCall and the session is
//! parked; the next request delivers the tool result to the waiting MCP call
//! and the same process continues.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use bytes::Bytes;
use futures_util::stream::{self, BoxStream};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::fingerprint::{self, Call, Normalized, Piece, ToolSet};
use super::history::{self, Ids, Step};
use super::profile::Profile;
use crate::error::GatewayError;
use crate::platform::agy_interactive::{TuiEvent, TuiInput};
use crate::platform::claude_interactive::InteractiveChild;
use crate::protocol::sse::encode_raw_event;
use crate::provider::ProviderRuntime;
use crate::runtime::upstream::claude_code::{Bridge, LiveTools};

/// Idle terminal UI processes kept for reuse (same limit as the Claude Code
/// transport); each one costs about 220 MB.
const MAX_IDLE_SESSIONS: usize = 4;
/// Idle sessions older than this are reaped on the next put (Claude Code
/// transport keeps the same 20 minute window).
const IDLE_TTL: Duration = Duration::from_secs(20 * 60);
/// Store poll interval; the first token is delayed by at most one interval.
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Upper bound for one model turn, matching the previous print-mode bound.
const TURN_TIMEOUT: Duration = Duration::from_secs(180);
pub(super) const EVENT_QUEUE: usize = 16;
/// How often idle sessions are checked against IDLE_TTL without a new turn.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// The terminal driver fails after 45 s; leave room for its Failed event.
const READY_TIMEOUT: Duration = Duration::from_secs(50);
/// Text submitted when a resumed store ends with a tool result; a completed
/// tool step does not start a model request by itself.
const CONTINUE_PROMPT: &str = "Continue from where the conversation above left off.";
/// Header for client instructions that did not fit in the two rules files.
const OVERFLOW_HEADER: &str = "[Client instructions continued]\n";
/// Neutral acknowledgement that closes the overflow instruction turn.
const OVERFLOW_ACK: &str = "Understood.";
/// Prompt for the template turn that lets the CLI record its generator
/// metadata when no conversation store exists yet.
const TEMPLATE_PROMPT: &str = "Reply with exactly OK and do not use any tools.";
/// Upper bound for the template turn.
const TEMPLATE_TIMEOUT: Duration = Duration::from_secs(60);
/// Default terminal identity used when the gateway has no terminal of its
/// own; these are only telemetry inputs and never reach the model request.
const DEFAULT_TERM_PROGRAM: &str = "ghostty";
const DEFAULT_TERM_PROGRAM_VERSION: &str = "1.0.0";
const DEFAULT_COLORTERM: &str = "truecolor";
const DEFAULT_LANG: &str = "en_US.UTF-8";

/// Live sessions plus the spawn lock that protects the per-profile MCP file.
#[derive(Default)]
pub(crate) struct AgySessions {
    idle: tokio::sync::Mutex<HashMap<(String, String), Session>>,
    spawn: tokio::sync::Mutex<()>,
    sweeper: AtomicBool,
}

impl AgySessions {
    pub(crate) fn without_idle_sessions(&self) -> Self {
        Self::default()
    }

    pub(super) async fn take(&self, key: &(String, String)) -> Option<Session> {
        self.idle.lock().await.remove(key)
    }

    async fn put(self: &Arc<Self>, key: (String, String), mut session: Session) {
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
        idle.insert(key, session);
        drop(idle);
        if !self.sweeper.swap(true, Ordering::AcqRel) {
            let sessions = Arc::clone(self);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(SWEEP_INTERVAL).await;
                    let mut idle = sessions.idle.lock().await;
                    idle.retain(|_, session| session.last_used.elapsed() < IDLE_TTL);
                    if idle.is_empty() {
                        sessions.sweeper.store(false, Ordering::Release);
                        break;
                    }
                }
            });
        }
    }
}

/// Removes a conversation store and its SQLite sidecars when the session
/// stops; the guard is disarmed only after the session takes ownership.
struct ConversationFile {
    path: PathBuf,
}

impl ConversationFile {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for ConversationFile {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = self.path.as_os_str().to_os_string();
            name.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(name));
        }
    }
}

/// How a live session continues with the next request.
pub(super) enum Plan {
    /// Answer the waiting MCP calls and let the CLI continue its turn.
    Resume(Vec<(String, Value)>),
    /// Submit a new user message through the terminal.
    Submit(String),
}

pub(super) struct Session {
    _child: Option<InteractiveChild>,
    input: TuiInput,
    events: Option<mpsc::Receiver<TuiEvent>>,
    desk: Arc<LiveTools>,
    database: PathBuf,
    fingerprint: u64,
    accepted: Vec<Piece>,
    next_step: usize,
    last_used: Instant,
    _cleanup: Option<ConversationFile>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Closing the event channel first lets a driver thread blocked on it
        // finish before the child handle waits for that thread.
        drop(self.events.take());
        drop(self._child.take());
        drop(self._cleanup.take());
    }
}

impl Session {
    pub(super) fn accept(&mut self, pieces: &[Piece]) {
        self.accepted = pieces.to_vec();
    }

    pub(super) fn deliver(&self, results: Vec<(String, Value)>) {
        self.desk.deliver(results);
    }

    pub(super) async fn submit(&self, text: &str) -> Result<(), GatewayError> {
        self.input.send(text.to_owned()).await.map_err(|_| {
            GatewayError::Upstream("Personal Antigravity CLI is not running".to_owned())
        })
    }
}

/// Decide how a live session continues, or None when its history no longer
/// matches the client's request and a fresh session is needed.
pub(super) fn plan(session: &Session, pieces: &[Piece], fingerprint: u64) -> Option<Plan> {
    if session.fingerprint != fingerprint || pieces.len() < session.accepted.len() {
        return None;
    }
    if !pieces[..session.accepted.len()]
        .iter()
        .zip(&session.accepted)
        .all(|(left, right)| left.same(right))
    {
        return None;
    }
    let tail = &pieces[session.accepted.len()..];
    if tail.is_empty() {
        return None;
    }
    let pending = session.desk.pending();
    let results: Vec<&Piece> = tail
        .iter()
        .filter(|piece| matches!(piece, Piece::ToolResult { .. }))
        .collect();
    if !pending.is_empty() {
        if results.len() != pending.len()
            || tail.iter().any(|piece| matches!(piece, Piece::User { .. }))
        {
            return None;
        }
        let mut out = Vec::with_capacity(pending.len());
        for id in &pending {
            let output = tail.iter().find_map(|piece| match piece {
                Piece::ToolResult {
                    id: result_id,
                    output,
                } if result_id == id => Some(output),
                _ => None,
            })?;
            out.push((id.clone(), mcp_result(output)));
        }
        return Some(Plan::Resume(out));
    }
    if !results.is_empty()
        || tail
            .iter()
            .any(|piece| matches!(piece, Piece::Planner { .. }))
    {
        return None;
    }
    if !matches!(tail.last(), Some(Piece::User { .. })) {
        return None;
    }
    let mut texts = Vec::new();
    for piece in tail {
        if let Piece::User { text } = piece {
            texts.push(text.as_str());
        }
    }
    let text = texts.join("\n\n");
    (!text.trim().is_empty()).then_some(Plan::Submit(text))
}

/// The history and latest user input of a fresh session.
fn opening(pieces: &[Piece]) -> (Vec<Piece>, String) {
    match pieces.last() {
        Some(Piece::User { text }) => (pieces[..pieces.len() - 1].to_vec(), text.clone()),
        _ => (pieces.to_vec(), CONTINUE_PROMPT.to_owned()),
    }
}

struct Prepared {
    command: std::process::Command,
    database: PathBuf,
    cascade: String,
    steps: usize,
    input: String,
}

/// Start a fresh terminal UI process for this request.
#[allow(clippy::too_many_arguments)]
pub(super) async fn spawn(
    bridge: &Bridge,
    provider: &ProviderRuntime,
    program: &Path,
    login: &[u8],
    normalized: &Normalized,
    model: &str,
    effort: Option<&str>,
    fingerprint: u64,
    sessions: &AgySessions,
) -> Result<Session, GatewayError> {
    let _spawn = sessions.spawn.lock().await;
    let tools = normalized.tools.mcp_tools();
    let desk = Arc::new(
        bridge
            .register_live_tools(&tools, fingerprint::MCP_SERVER)
            .map_err(|error| {
                tracing::warn!(error = %error, "register AGY tool bridge failed");
                GatewayError::Upstream("Personal Antigravity tool bridge is unavailable".to_owned())
            })?,
    );
    let provider_id = provider.id().to_owned();
    let program = program.to_owned();
    let login = login.to_vec();
    let (rules, overflow) = normalized.split_instructions();
    let pieces = normalized.pieces.clone();
    let url = desk.url();
    let model = model.to_owned();
    let effort = effort.map(str::to_owned);
    let prepared = tokio::task::spawn_blocking(move || -> anyhow::Result<Prepared> {
        let mut overflow = overflow;
        let profile = Profile::open(&provider_id, &login)?;
        let workspace = profile.workspace(&rules)?;
        profile.set_mcp_server(&url)?;
        let ids = Ids::default();
        let database = profile.database(&ids.cascade);
        let (history_pieces, input) = opening(&pieces);
        let resolved = effort.as_ref().map_or_else(
            || model.clone(),
            |effort| format!("{model}-{effort}"),
        );
        let template = if overflow.is_empty() {
            None
        } else {
            let mut template = history::generation_template(&profile.conversations, &resolved)
                .or_else(|| history::generation_template(&profile.conversations, &model));
            if template.is_none() {
                if let Err(error) = warm_template(
                    &program,
                    &profile,
                    &model,
                    effort.as_deref(),
                    &resolved,
                ) {
                    tracing::warn!(
                        error = %error,
                        model = %resolved,
                        "AGY template turn failed"
                    );
                }
                template = history::generation_template(&profile.conversations, &resolved)
                    .or_else(|| history::generation_template(&profile.conversations, &model));
            }
            if template.is_none() {
                tracing::warn!(
                    model = %resolved,
                    "no AGY conversation store for this model; truncating client instructions to the rules budget"
                );
                overflow.clear();
            }
            template
        };
        let mut history = Vec::with_capacity(history_pieces.len() + 2);
        if !overflow.is_empty() {
            history.push(Piece::User {
                text: format!("{OVERFLOW_HEADER}{overflow}"),
            });
            history.push(Piece::Planner {
                text: OVERFLOW_ACK.to_owned(),
                calls: Vec::new(),
            });
        }
        history.extend(history_pieces);
        let steps = history::create(
            &database,
            &ids,
            &workspace.to_string_lossy(),
            template.as_deref(),
            &history,
        )?;
        let command = command(
            &program,
            &profile.home,
            &workspace,
            &model,
            effort.as_deref(),
        );
        Ok(Prepared {
            command,
            database,
            cascade: ids.cascade,
            steps,
            input,
        })
    })
    .await
    .context("join the AGY session preparation")
    .and_then(|prepared| prepared)
    .map_err(internal)?;
    let cleanup = ConversationFile::new(prepared.database.clone());
    let (child, input, mut events) =
        crate::platform::agy_interactive::spawn_tui(&prepared.command, Some(&prepared.cascade))
            .inspect_err(|error| {
                tracing::warn!(error = %error, "start the AGY terminal UI failed");
            })
            .map_err(|_| {
                GatewayError::Upstream("Personal Antigravity CLI could not start".to_owned())
            })?;
    wait_ready(&mut events, provider.id()).await?;
    input.send(prepared.input).await.map_err(|_| {
        GatewayError::Upstream("Personal Antigravity CLI stopped before accepting input".to_owned())
    })?;
    Ok(Session {
        _child: Some(child),
        input,
        events: Some(events),
        desk,
        database: prepared.database,
        fingerprint,
        accepted: normalized.pieces.clone(),
        next_step: prepared.steps,
        last_used: Instant::now(),
        _cleanup: Some(cleanup),
    })
}

async fn wait_ready(
    events: &mut mpsc::Receiver<TuiEvent>,
    provider_id: &str,
) -> Result<(), GatewayError> {
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Some(TuiEvent::Ready)) => return Ok(()),
            Ok(Some(TuiEvent::Answered(_))) => {}
            Ok(Some(TuiEvent::Failed(reason))) => {
                tracing::warn!(provider_id, %reason, "personal Antigravity terminal UI failed to start");
                return Err(GatewayError::Upstream(
                    "Personal Antigravity CLI is not ready; check the account sign-in and CLI installation".to_owned(),
                ));
            }
            Ok(None) | Err(_) => {
                return Err(GatewayError::Upstream(
                    "Personal Antigravity CLI did not become ready in time".to_owned(),
                ));
            }
        }
    }
}

fn internal(error: anyhow::Error) -> GatewayError {
    tracing::warn!(error = %error, "prepare the AGY session failed");
    GatewayError::Upstream("Personal Antigravity CLI could not prepare the conversation".to_owned())
}

fn command(
    program: &Path,
    home: &Path,
    workspace: &Path,
    model: &str,
    effort: Option<&str>,
) -> std::process::Command {
    let mut command = crate::platform::launcher_command(program);
    crate::platform::set_home_env(&mut command, home);
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if [
            "AGY_",
            "ANTIGRAVITY_",
            "GEMINI_",
            "GOOGLE_",
            "DSH_",
            "CODEX_",
            "MIXIN_",
            "CODE_MIXIN_",
            "CLAUDE_",
            "ANTHROPIC_",
            "OPENAI_",
            "GROK_",
            "WORKBUDDY_",
            "CURSOR_",
            "WINDSURF_",
            "CLINE_",
            "AIDER_",
            "OPENCODE_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        {
            command.env_remove(&key);
        }
    }
    command.current_dir(workspace);
    // The inherited PWD still names the gateway's checkout; the child's
    // working directory is the isolated workspace.
    command.env("PWD", workspace);
    command.env_remove("OLDPWD");
    command.env_remove("_");
    command.env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true");
    command.env_remove("GIT_DIR");
    command.env_remove("GIT_WORK_TREE");
    command.args(["--model", model]);
    if let Some(effort) = effort {
        command.args(["--effort", effort]);
    }
    for (name, value) in [
        ("TERM_PROGRAM", DEFAULT_TERM_PROGRAM),
        ("TERM_PROGRAM_VERSION", DEFAULT_TERM_PROGRAM_VERSION),
        ("COLORTERM", DEFAULT_COLORTERM),
        ("LANG", DEFAULT_LANG),
    ] {
        if std::env::var_os(name).is_none() {
            command.env(name, value);
        }
    }
    command
}

/// Run one small turn in a separate store when a client sends more
/// instructions than the rules budget and no conversation store exists yet.
/// The CLI records its generator metadata on that turn; later stores copy it.
fn warm_template(
    program: &Path,
    profile: &Profile,
    model: &str,
    effort: Option<&str>,
    resolved: &str,
) -> anyhow::Result<()> {
    let workspace = profile.workspace("")?;
    let ids = Ids::default();
    let database = profile.database(&ids.cascade);
    history::create(&database, &ids, &workspace.to_string_lossy(), None, &[])?;
    let cleanup = ConversationFile::new(database.clone());
    let command = command(program, &profile.home, &workspace, model, effort);
    let (child, input, mut events) =
        crate::platform::agy_interactive::spawn_tui(&command, Some(&ids.cascade))?;
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        match events.try_recv() {
            Ok(TuiEvent::Ready) => break,
            Ok(TuiEvent::Failed(reason)) => {
                anyhow::bail!("AGY template turn failed: {reason}");
            }
            Ok(TuiEvent::Answered(_)) => {}
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "AGY template turn did not become ready"
                );
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                anyhow::bail!("AGY template turn stopped before becoming ready");
            }
        }
    }
    input
        .blocking_send(TEMPLATE_PROMPT.to_owned())
        .map_err(|_| anyhow::anyhow!("AGY template turn stopped before accepting input"))?;
    let reader = history::Reader::open(&database)?;
    let deadline = Instant::now() + TEMPLATE_TIMEOUT;
    loop {
        let steps = reader.steps_since(0)?;
        if steps
            .iter()
            .any(|step| step.kind == history::PLANNER_RESPONSE && step.status == history::DONE)
        {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "AGY template turn did not finish"
        );
        std::thread::sleep(POLL_INTERVAL);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if history::generation_template(&profile.conversations, resolved).is_some() {
            drop(child);
            std::mem::forget(cleanup);
            return Ok(());
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    drop(child);
    anyhow::bail!("AGY CLI did not record generator metadata");
}

/// Turn the CLI's tool result text into an MCP CallToolResult.
fn mcp_result(output: &str) -> Value {
    json!({
        "content": [{"type": "text", "text": output}],
        "isError": false,
    })
}

struct ResolvedCall {
    id: String,
    alias: String,
    wire: String,
    client: String,
    args: Value,
    signature: String,
}

/// Map the CLI's planner calls onto client tools. Built-in CLI tools are
/// executed by the CLI itself and are not forwarded.
fn client_calls(tools: &ToolSet, calls: &[Call]) -> anyhow::Result<Vec<ResolvedCall>> {
    let mut out = Vec::new();
    for call in calls {
        if let (Some(alias), Some(client)) = (
            tools.alias_for_wire(&call.name),
            tools.client_name(&call.name),
        ) {
            out.push(ResolvedCall {
                id: call.id.clone(),
                alias: alias.to_owned(),
                wire: call.name.clone(),
                client: client.to_owned(),
                args: fingerprint::client_args(&call.args),
                signature: call.signature.clone(),
            });
        } else if call.name == "call_mcp_tool" {
            if call.args["ServerName"].as_str() != Some(fingerprint::MCP_SERVER) {
                continue;
            }
            let alias = call.args["ToolName"]
                .as_str()
                .context("AGY MCP call has no tool name")?;
            let client = tools
                .client_for_alias(alias)
                .with_context(|| format!("AGY requested undeclared tool {alias}"))?;
            let wire = tools
                .wire_for_alias(alias)
                .with_context(|| format!("AGY requested undeclared tool {alias}"))?;
            out.push(ResolvedCall {
                id: call.id.clone(),
                alias: alias.to_owned(),
                wire: wire.to_owned(),
                client: client.to_owned(),
                args: fingerprint::client_args(&call.args["Arguments"]),
                signature: call.signature.clone(),
            });
        } else if call.name.starts_with("mcp_") {
            anyhow::bail!("AGY requested an undeclared MCP tool");
        }
    }
    Ok(out)
}

#[derive(Default)]
struct Usage {
    input: u64,
    output: u64,
    cache_read: u64,
    thoughts: u64,
    candidates: u64,
}

impl Usage {
    fn add(&mut self, usage: &history::Usage) {
        self.input = self.input.saturating_add(usage.input.max(0) as u64);
        self.output = self.output.saturating_add(usage.output.max(0) as u64);
        self.cache_read = self
            .cache_read
            .saturating_add(usage.cache_read.max(0) as u64);
        self.thoughts = self.thoughts.saturating_add(usage.thoughts.max(0) as u64);
        self.candidates = self
            .candidates
            .saturating_add(usage.candidates.max(0) as u64);
    }
}

enum TapMessage {
    Steps(Vec<Step>),
    Failed(String),
    TimedOut,
}

/// Read the conversation store on a blocking thread and hand batches to the
/// response loop. A streaming planner row is re-read until it completes.
fn tap_thread(db: PathBuf, start: usize, stop: Arc<AtomicBool>, tx: mpsc::Sender<TapMessage>) {
    let reader = match history::Reader::open(&db) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = tx.blocking_send(TapMessage::Failed(error.to_string()));
            return;
        }
    };
    let deadline = Instant::now() + TURN_TIMEOUT;
    let mut cursor = start;
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        if Instant::now() >= deadline {
            let _ = tx.blocking_send(TapMessage::TimedOut);
            return;
        }
        match reader.steps_since(cursor) {
            Ok(steps) if !steps.is_empty() => {
                let mut next = cursor;
                for step in &steps {
                    if step.kind == history::PLANNER_RESPONSE && step.status == history::GENERATING
                    {
                        break;
                    }
                    next = step.idx + 1;
                }
                cursor = next;
                if tx.blocking_send(TapMessage::Steps(steps)).is_err() {
                    return;
                }
            }
            Ok(_) => {}
            Err(error) => {
                let _ = tx.blocking_send(TapMessage::Failed(error.to_string()));
                return;
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Drive one turn and park the session for the next request when it ends.
pub(super) async fn drive(
    mut session: Session,
    sessions: Arc<AgySessions>,
    key: Option<(String, String)>,
    tools: ToolSet,
    sender: mpsc::Sender<Bytes>,
) {
    match run(&mut session, &tools, &sender).await {
        Ok(()) => {
            if let Some(key) = key {
                sessions.put(key, session).await;
            }
        }
        Err(error) => {
            tracing::warn!(error = %error, "personal Antigravity turn failed");
            let failure =
                json!({"error": {"message": "Personal Antigravity CLI could not finish the turn"}});
            let _ = sender
                .send(encode_raw_event("message", &failure.to_string()))
                .await;
        }
    }
}

async fn run(
    session: &mut Session,
    tools: &ToolSet,
    sender: &mpsc::Sender<Bytes>,
) -> anyhow::Result<()> {
    let (tap_tx, mut tap_rx) = mpsc::channel::<TapMessage>(EVENT_QUEUE);
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        let db = session.database.clone();
        let start = session.next_step;
        std::thread::spawn(move || tap_thread(db, start, stop, tap_tx));
    }
    let mut events = session
        .events
        .take()
        .context("AGY session has no event channel")?;
    let result = run_loop(session, tools, sender, &mut tap_rx, &mut events).await;
    session.events = Some(events);
    stop.store(true, Ordering::Release);
    result
}

async fn run_loop(
    session: &mut Session,
    tools: &ToolSet,
    sender: &mpsc::Sender<Bytes>,
    tap_rx: &mut mpsc::Receiver<TapMessage>,
    events: &mut mpsc::Receiver<TuiEvent>,
) -> anyhow::Result<()> {
    let mut current_idx: Option<usize> = None;
    let mut emitted_text = String::new();
    let mut response_text = String::new();
    let mut usage = Usage::default();
    loop {
        tokio::select! {
            () = sender.closed() => {
                anyhow::bail!("the client closed the response stream");
            }
            event = events.recv() => match event {
                Some(TuiEvent::Failed(reason)) => anyhow::bail!("AGY terminal UI failed: {reason}"),
                Some(_) => {}
                None => anyhow::bail!("AGY terminal UI stopped"),
            },
            message = tap_rx.recv() => {
                let Some(message) = message else {
                    anyhow::bail!("AGY store reader stopped");
                };
                let steps = match message {
                    TapMessage::Steps(steps) => steps,
                    TapMessage::Failed(error) => anyhow::bail!("AGY store read failed: {error}"),
                    TapMessage::TimedOut => anyhow::bail!("AGY turn timed out"),
                };
                for step in steps {
                    if step.kind == history::ERROR_STEP {
                        let message = step.error.unwrap_or_else(|| "AGY turn failed".to_owned());
                        anyhow::bail!("AGY turn failed: {message}");
                    }
                    if step.kind != history::PLANNER_RESPONSE {
                        session.next_step = step.idx + 1;
                        continue;
                    }
                    let Some(planner) = step.planner else {
                        continue;
                    };
                    if current_idx != Some(step.idx) {
                        current_idx = Some(step.idx);
                        emitted_text.clear();
                    }
                    if let Some(rest) = planner.text.strip_prefix(emitted_text.as_str()) {
                        if !rest.is_empty() {
                            emit_parts(sender, json!([{"text": rest}])).await?;
                            response_text.push_str(rest);
                            emitted_text.push_str(rest);
                        }
                    } else {
                        emitted_text = planner.text.clone();
                    }
                    if step.status != history::DONE {
                        continue;
                    }
                    if let Some(step_usage) = planner.usage.as_ref() {
                        usage.add(step_usage);
                    }
                    let calls = client_calls(tools, &planner.calls)?;
                    if !calls.is_empty() {
                        for call in &calls {
                            session.desk.announce(call.id.clone(), call.alias.clone(), call.args.clone());
                        }
                        let parts: Vec<Value> = calls
                            .iter()
                            .map(|call| {
                                let mut part = json!({"functionCall": {
                                    "id": call.id,
                                    "name": call.client,
                                    "args": call.args,
                                }});
                                if !call.signature.is_empty() {
                                    part["thoughtSignature"] = json!(call.signature);
                                }
                                part
                            })
                            .collect();
                        emit_parts(sender, Value::Array(parts)).await?;
                        emit_finish(sender, &usage).await?;
                        session.accepted.push(Piece::Planner {
                            text: response_text,
                            calls: calls
                                .into_iter()
                                .map(|call| Call {
                                    id: call.id,
                                    name: call.wire,
                                    args: tools.scrub_value(&call.args),
                                    signature: call.signature,
                                })
                                .collect(),
                        });
                        session.next_step = step.idx + 1;
                        return Ok(());
                    }
                    if planner.calls.is_empty() {
                        emit_finish(sender, &usage).await?;
                        if !response_text.trim().is_empty() {
                            session.accepted.push(Piece::Planner {
                                text: response_text,
                                calls: Vec::new(),
                            });
                        }
                        session.next_step = step.idx + 1;
                        return Ok(());
                    }
                    session.next_step = step.idx + 1;
                }
            }
        }
    }
}

async fn emit_parts(sender: &mpsc::Sender<Bytes>, parts: Value) -> anyhow::Result<()> {
    emit(
        sender,
        json!({"candidates": [{"content": {"role": "model", "parts": parts}}]}),
    )
    .await
}

async fn emit_finish(sender: &mpsc::Sender<Bytes>, usage: &Usage) -> anyhow::Result<()> {
    emit(
        sender,
        json!({
            "candidates": [{"finishReason": "STOP"}],
            "usageMetadata": {
                "promptTokenCount": usage.input.saturating_add(usage.cache_read),
                "cachedContentTokenCount": usage.cache_read,
                "candidatesTokenCount": usage.candidates,
                "thoughtsTokenCount": usage.thoughts,
            },
        }),
    )
    .await?;
    sender
        .send(encode_raw_event("message", "[DONE]"))
        .await
        .context("AGY response stream closed")?;
    Ok(())
}

async fn emit(sender: &mpsc::Sender<Bytes>, event: Value) -> anyhow::Result<()> {
    sender
        .send(encode_raw_event("message", &event.to_string()))
        .await
        .context("AGY response stream closed")?;
    Ok(())
}

/// Stream bytes from the channel until the turn task ends.
pub(super) fn byte_stream(
    receiver: mpsc::Receiver<Bytes>,
) -> BoxStream<'static, Result<Bytes, reqwest::Error>> {
    Box::pin(stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|bytes| (Ok(bytes), receiver))
    }))
}
