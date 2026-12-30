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

use anyhow::{Context, bail};
use base64::Engine;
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
use crate::protocol::gemini::LOADED_TOOL_DISPATCHER;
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
/// How long to wait after an AGY CLI error step for its in-process retry.
/// The CLI logs `attempt 1 failed (...), retrying in 4s` and would retry if
/// the gateway did not drop the session on the first ERROR_STEP.
const ERROR_RETRY_GRACE: Duration = Duration::from_secs(60);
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
/// Keep the CLI from auto-compacting injected histories: the gateway writes
/// conversation stores itself and the CLI's summarization hook expects native
/// per-turn generator metadata once it triggers. The model context window is
/// far larger than the conversations the gateway injects.
const AUTO_COMPACT_OVERRIDE: &str = "95%";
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
        let session = self.idle.lock().await.remove(key)?;
        (session.last_used.elapsed() < IDLE_TTL).then_some(session)
    }

    pub(super) async fn put(self: &Arc<Self>, key: (String, String), mut session: Session) {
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
    upload_dir: PathBuf,
}

impl ConversationFile {
    fn new(path: PathBuf, upload_dir: PathBuf) -> Self {
        Self { path, upload_dir }
    }
}

impl Drop for ConversationFile {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = self.path.as_os_str().to_os_string();
            name.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(name));
        }
        let _ = std::fs::remove_dir_all(&self.upload_dir);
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
    model_family: String,
    pub(super) fingerprint: u64,
    /// Expiry of the access-token document the CLI was started with. The CLI
    /// reads that document once at startup and never sees a later refresh.
    login_expiry: chrono::DateTime<chrono::Utc>,
    pub(super) accepted: Vec<Piece>,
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
    pub(super) fn started_with_login_expiry(&self, expiry: chrono::DateTime<chrono::Utc>) -> bool {
        self.login_expiry == expiry
    }

    pub(super) fn accept(&mut self, pieces: &[Piece]) {
        self.accepted = pieces.to_vec();
    }

    pub(super) fn has_pending_calls(&self) -> bool {
        !self.desk.pending().is_empty()
    }

    pub(super) async fn submit(&self, text: &str) -> Result<(), GatewayError> {
        self.input.send(text.to_owned()).await.map_err(|_| {
            GatewayError::Upstream("Personal Antigravity CLI is not running".to_owned())
        })
    }

    /// Add the chat model family to the last generation metadata when the
    /// CLI omitted it, so the checkpointer can summarize the conversation.
    pub(super) async fn ensure_model_family(&self) -> anyhow::Result<()> {
        let database = self.database.clone();
        let family = self.model_family.clone();
        tokio::task::spawn_blocking(move || history::ensure_model_family(&database, &family))
            .await?
    }
}

/// Apply the next plan to a live session after patching its generation
/// metadata so the CLI's checkpointer sees the chat model family. Discard
/// the process if its MCP request ended before the caller returned. The
/// second value records whether the send reservation already committed.
pub(super) async fn continue_session(
    session: Session,
    plan: Plan,
    transport: &super::UpstreamAccess,
) -> Result<(Option<Session>, bool), GatewayError> {
    if let Err(error) = session.ensure_model_family().await {
        tracing::warn!(error = %error, "AGY generation metadata patch failed");
    }
    match plan {
        Plan::Resume(results) => {
            let mut charged = false;
            if let Some((release, interrupted)) = session.desk.stage(results) {
                // Release the whole batch only after authorization. A late
                // cancellation can race a committed debit, which stays valid
                // for the replacement process.
                charged = transport.charge_send(Some(interrupted)).await?;
                if charged && !interrupted.is_cancelled() {
                    release.send_replace(true);
                    return Ok((Some(session), true));
                }
            }
            tracing::warn!(
                charged,
                "AGY MCP request closed; rebuilding from client history"
            );
            Ok((None, charged))
        }
        Plan::Submit(text) => {
            transport.charge_send(None).await?;
            session.submit(&text).await?;
            Ok((Some(session), true))
        }
    }
}

/// Decide how a live session continues, or None when its history no longer
/// matches the client's request and a fresh session is needed.
pub(super) fn plan(session: &Session, pieces: &[Piece], fingerprint: u64) -> Option<Plan> {
    let plan = plan_inner(session, pieces, fingerprint);
    if let Err(reason) = &plan {
        tracing::debug!(
            reason = *reason,
            accepted_pieces = session.accepted.len(),
            pieces = pieces.len(),
            "AGY session cannot continue"
        );
    }
    plan.ok()
}

fn plan_inner(session: &Session, pieces: &[Piece], fingerprint: u64) -> Result<Plan, &'static str> {
    if session.fingerprint != fingerprint {
        return Err("fingerprint_changed");
    }
    if pieces.len() < session.accepted.len() {
        return Err("history_shorter");
    }
    if pieces[..session.accepted.len()]
        .iter()
        .zip(&session.accepted)
        .any(|(left, right)| !left.same(right))
    {
        return Err("prefix_mismatch");
    }
    let tail = &pieces[session.accepted.len()..];
    if tail.is_empty() {
        return Err("empty_tail");
    }
    let pending = session.desk.pending();
    let results: Vec<&Piece> = tail
        .iter()
        .filter(|piece| matches!(piece, Piece::ToolResult { .. }))
        .collect();
    if !pending.is_empty() {
        if results.len() != pending.len() {
            return Err("pending_results_mismatch");
        }
        let mut extra_text = Vec::new();
        for piece in tail {
            if let Piece::User { text, media } = piece {
                if !media.is_empty() {
                    return Err("user_media_requires_new_session");
                }
                extra_text.push(text.as_str());
            }
        }
        let mut out = Vec::with_capacity(pending.len());
        for id in &pending {
            let output = tail
                .iter()
                .find_map(|piece| match piece {
                    Piece::ToolResult {
                        id: result_id,
                        output,
                        media,
                    } if result_id == id => Some(output),
                    _ => None,
                })
                .ok_or("pending_result_missing")?;
            let media = tail
                .iter()
                .find_map(|piece| match piece {
                    Piece::ToolResult {
                        id: result_id,
                        media,
                        ..
                    } if result_id == id => Some(media),
                    _ => None,
                })
                .ok_or("pending_media_missing")?;
            out.push((id.clone(), mcp_result(output, media)));
        }
        if !extra_text.is_empty() {
            // An agent message can arrive in the same request as the tool
            // result it was waiting for. The CLI is parked inside the MCP call
            // and accepts only the result; append the text to that result so
            // the same conversation continues (a respawn drops the provider's
            // prompt cache).
            if let Some((_, result)) = out.first_mut()
                && let Some(content) = result.get_mut("content").and_then(Value::as_array_mut)
            {
                content.push(json!({"type": "text", "text": extra_text.join("\n\n")}));
            }
        }
        return Ok(Plan::Resume(out));
    }
    if !results.is_empty()
        || tail
            .iter()
            .any(|piece| matches!(piece, Piece::Planner { .. }))
    {
        return Err("tail_has_tool_results_or_planner");
    }
    if !matches!(tail.last(), Some(Piece::User { .. })) {
        return Err("tail_not_user");
    }
    let mut texts = Vec::new();
    for piece in tail {
        if let Piece::User { text, media } = piece {
            if !media.is_empty() {
                return Err("user_media_requires_new_session");
            }
            texts.push(text.as_str());
        }
    }
    let text = texts.join("\n\n");
    if text.trim().is_empty() {
        return Err("empty_user_text");
    }
    Ok(Plan::Submit(text))
}

/// The history and latest user input of a fresh session.
fn opening(pieces: &[Piece]) -> (Vec<Piece>, String) {
    match pieces.last() {
        Some(Piece::User { text, media }) if media.is_empty() => {
            (pieces[..pieces.len() - 1].to_vec(), text.clone())
        }
        _ => (pieces.to_vec(), CONTINUE_PROMPT.to_owned()),
    }
}

struct Prepared {
    command: std::process::Command,
    database: PathBuf,
    upload_dir: PathBuf,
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
    login_expiry: chrono::DateTime<chrono::Utc>,
    normalized: &Normalized,
    model: &str,
    effort: Option<&str>,
    fingerprint: u64,
    sessions: &AgySessions,
    charge_on_start: Option<&super::UpstreamAccess>,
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
    let model_family = fingerprint::model_family(&model);
    let family_for_prepare = model_family.clone();
    let effort = effort.map(str::to_owned);
    let prepared = tokio::task::spawn_blocking(move || -> anyhow::Result<Prepared> {
        let profile = Profile::open(&provider_id, &login)?;
        let workspace = profile.workspace(&rules)?;
        // The CLI's default three-minute MCP deadline would let it generate
        // new calls while the client is still working. Let the idle reaper
        // retire this process first, including the time until its next sweep.
        profile.set_mcp_server(&url, IDLE_TTL + SWEEP_INTERVAL)?;
        let ids = Ids::default();
        let database = profile.database(&ids.cascade);
        let (mut history_pieces, mut input) = opening(&pieces);
        if !overflow.is_empty() {
            let header = format!("{OVERFLOW_HEADER}{overflow}\n\n");
            if let Some(Piece::User { text, .. }) = history_pieces.first_mut() {
                *text = format!("{header}{text}");
            } else {
                input = format!("{header}{input}");
            }
        }
        // The CLI's own clipboard upload copies images to
        // `<app_data>/brain/<cascade>/.user_uploaded`; mirror that layout.
        let upload_dir = profile
            .app_data
            .join("brain")
            .join(&ids.cascade)
            .join(".user_uploaded");
        let steps = history::create(
            &database,
            &ids,
            &workspace.to_string_lossy(),
            &history_pieces,
            &upload_dir,
        )?;
        if let Err(error) = history::ensure_model_family(&database, &family_for_prepare) {
            tracing::warn!(error = %error, "AGY generation metadata patch failed");
        }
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
            upload_dir,
            cascade: ids.cascade,
            steps,
            input,
        })
    })
    .await
    .context("join the AGY session preparation")
    .and_then(|prepared| prepared)
    .map_err(internal)?;
    let cleanup = ConversationFile::new(prepared.database.clone(), prepared.upload_dir);
    let (child, input, mut events) =
        crate::platform::agy_interactive::spawn_tui(&prepared.command, Some(&prepared.cascade))
            .inspect_err(|error| {
                tracing::warn!(error = %error, "start the AGY terminal UI failed");
            })
            .map_err(|_| {
                GatewayError::Upstream("Personal Antigravity CLI could not start".to_owned())
            })?;
    wait_ready(&mut events, provider.id()).await?;
    if let Some(transport) = charge_on_start {
        transport.charge_send(None).await?;
    }
    input.send(prepared.input).await.map_err(|_| {
        GatewayError::Upstream("Personal Antigravity CLI stopped before accepting input".to_owned())
    })?;
    Ok(Session {
        _child: Some(child),
        input,
        events: Some(events),
        desk,
        database: prepared.database,
        model_family,
        fingerprint,
        login_expiry,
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
            "CASCADE_",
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
    command.env("AGY_CLI_AUTO_COMPACT_OVERRIDE", AUTO_COMPACT_OVERRIDE);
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

/// Turn the client's tool result text and images into an MCP CallToolResult.
fn mcp_result(output: &str, media: &[super::fingerprint::Media]) -> Value {
    let mut content = vec![json!({"type": "text", "text": output})];
    for image in media {
        content.push(json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(&image.data),
            "mimeType": image.mime_type,
        }));
    }
    json!({
        "content": content,
        "isError": false,
    })
}

struct ResolvedCall {
    id: String,
    alias: String,
    wire: String,
    client: String,
    args: Value,
    /// Arguments the CLI sent on the MCP call, when a dispatcher call was
    /// rewritten into the client tool it named. Kept for tool-desk matching.
    announced_args: Option<Value>,
    signature: String,
}

/// Map the CLI's planner calls onto client tools. Built-in CLI tools are
/// executed by the CLI itself and are not forwarded.
fn client_calls(tools: &ToolSet, calls: &[Call]) -> anyhow::Result<Vec<ResolvedCall>> {
    let mut out = Vec::new();
    for call in calls {
        let resolved = if let (Some(alias), Some(client)) = (
            tools.alias_for_wire(&call.name),
            tools.client_name(&call.name),
        ) {
            ResolvedCall {
                id: call.id.clone(),
                alias: alias.to_owned(),
                wire: call.name.clone(),
                client: client.to_owned(),
                args: tools.client_args(&call.args),
                announced_args: None,
                signature: call.signature.clone(),
            }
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
            ResolvedCall {
                id: call.id.clone(),
                alias: alias.to_owned(),
                wire: wire.to_owned(),
                client: client.to_owned(),
                args: tools.client_args(&call.args["Arguments"]),
                announced_args: None,
                signature: call.signature.clone(),
            }
        } else if call.name.starts_with("mcp_") {
            anyhow::bail!("AGY requested an undeclared MCP tool");
        } else {
            continue;
        };
        out.push(dispatch_loaded_tool(tools, resolved)?);
    }
    Ok(out)
}

/// Rewrite a call to the stable loaded-tool dispatcher into the client tool it
/// named. The dispatcher keeps Gemini's declared tool list (and its cached
/// prompt prefix) unchanged after a tool_search result.
fn dispatch_loaded_tool(tools: &ToolSet, call: ResolvedCall) -> anyhow::Result<ResolvedCall> {
    if !tools.has_loaded_tool_dispatcher() || call.client != LOADED_TOOL_DISPATCHER {
        return Ok(call);
    }
    let target = call
        .args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .context("AGY loaded tool dispatcher call has no tool name")?
        .to_owned();
    if target == LOADED_TOOL_DISPATCHER {
        bail!("AGY loaded tool dispatcher cannot call itself");
    }
    let arguments = call
        .args
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !arguments.is_object() {
        bail!("AGY loaded tool dispatcher arguments must be an object");
    }
    let namespace = call
        .args
        .get("namespace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|namespace| !namespace.is_empty());
    let flattened = match namespace {
        Some(namespace) => format!("{namespace}__{target}"),
        None => target,
    };
    let flattened = crate::protocol::convert::sanitize_tool_name(&flattened);
    let wire = tools
        .wire_name(&flattened)
        .map(str::to_owned)
        .unwrap_or_else(|| fingerprint::standalone_wire(&flattened));
    Ok(ResolvedCall {
        client: flattened,
        wire,
        args: arguments,
        announced_args: Some(call.args),
        ..call
    })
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

/// Drive one warmup turn on a resident session, then restore `accepted`:
/// the client never saw this exchange.
pub(super) async fn drive_warm(
    mut session: Session,
    sessions: Arc<AgySessions>,
    key: (String, String),
    tools: ToolSet,
    sender: mpsc::Sender<Bytes>,
    accepted: Vec<Piece>,
) {
    match run(&mut session, &tools, &sender).await {
        Ok(()) => {
            if session.has_pending_calls() {
                // The warmup reply called a tool instead of answering: the
                // session is parked on a call the client never saw. Drop it
                // rather than leave an unusable session in the idle map.
                return;
            }
            session.accepted = accepted;
            sessions.put(key, session).await;
        }
        Err(error) => {
            tracing::warn!(error = %error, "personal Antigravity warmup turn failed");
            let failure = json!(
                {"error": {"message": "Personal Antigravity CLI could not finish the warmup turn"}}
            );
            let _ = sender
                .send(encode_raw_event("message", &failure.to_string()))
                .await;
        }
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
    // The CLI retries a transient API error in-process and writes an
    // ERROR_STEP for the failed attempt first. Give the retry a grace window
    // instead of failing the turn (and dropping the session) immediately.
    let mut pending_error: Option<String> = None;
    let mut error_deadline: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            () = sender.closed() => {
                anyhow::bail!("the client closed the response stream");
            }
            event = events.recv() => match event {
                Some(TuiEvent::Failed(reason)) => anyhow::bail!("AGY terminal UI failed: {reason}"),
                Some(_) => {}
                None => {
                    if let Some(message) = pending_error {
                        anyhow::bail!("AGY turn failed: {message}");
                    }
                    anyhow::bail!("AGY terminal UI stopped");
                }
            },
            () = async move {
                match error_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                anyhow::bail!(
                    "AGY turn failed: {}",
                    pending_error.unwrap_or_else(|| "AGY turn failed".to_owned())
                );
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
                        pending_error = Some(message);
                        error_deadline = Some(tokio::time::Instant::now() + ERROR_RETRY_GRACE);
                        session.next_step = step.idx + 1;
                        continue;
                    }
                    if step.kind != history::PLANNER_RESPONSE {
                        session.next_step = step.idx + 1;
                        continue;
                    }
                    let Some(planner) = step.planner else {
                        continue;
                    };
                    if pending_error.take().is_some() {
                        // The CLI retried and answered: start the response over.
                        error_deadline = None;
                        emitted_text.clear();
                        response_text.clear();
                    }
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
                            session.desk.announce(
                                call.id.clone(),
                                call.alias.clone(),
                                call.announced_args.clone().unwrap_or_else(|| call.args.clone()),
                            );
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
                            text: tools.scrub_text(&response_text),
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
                        let text = tools.scrub_text(&response_text);
                        if !text.trim().is_empty() {
                            session.accepted.push(Piece::Planner {
                                text,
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
