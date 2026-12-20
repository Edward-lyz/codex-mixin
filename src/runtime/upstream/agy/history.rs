//! The AGY CLI trajectory store (SQLite user_version 1). AGY itself loads
//! these rows through --resume. A store written here follows the layout the
//! CLI writes for its default agent, so a resumed conversation keeps the
//! native prompt, tools and request labels.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use base64::Engine;
use prost::Message;
use prost::encoding::{bytes, int32, int64, string};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::Value;
use uuid::Uuid;

use super::fingerprint::{Call, Piece};

const USER_INPUT: i32 = 14;
pub(super) const PLANNER_RESPONSE: i32 = 15;
/// Step type the CLI writes when a turn fails before the planner responds.
pub(super) const ERROR_STEP: i32 = 17;
const GENERIC_TOOL: i32 = 132;
/// Step status the CLI records for a finished step.
pub(super) const DONE: i32 = 3;
/// Step status the CLI records while a planner response streams.
pub(super) const GENERATING: i32 = 8;
/// Trajectory row type (Cascade) and source (Antigravity CLI).
const TRAJECTORY_TYPE: i32 = 4;
const TRAJECTORY_SOURCE: i32 = 17;
/// Project label the CLI writes for its default local project.
const PROJECT_ID: &str = "default-cli-project";

const SCHEMA: &str = "
    PRAGMA user_version = 1;
    CREATE TABLE trajectory_meta (
        trajectory_id TEXT PRIMARY KEY, cascade_id TEXT,
        trajectory_type INTEGER, source INTEGER
    );
    CREATE TABLE steps (
        idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL DEFAULT 0,
        status INTEGER NOT NULL DEFAULT 0, has_subtrajectory NUMERIC NOT NULL DEFAULT FALSE,
        metadata BLOB, error_details BLOB, permissions BLOB, task_details BLOB,
        render_info BLOB, step_payload BLOB, step_format INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX idx_steps_status ON steps(status);
    CREATE INDEX idx_steps_step_type ON steps(step_type);
    CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB, size INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE executor_metadata (idx INTEGER PRIMARY KEY, data BLOB);
    CREATE TABLE parent_references (idx INTEGER PRIMARY KEY, data BLOB);
    CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY DEFAULT 'main', data BLOB);
    CREATE TABLE battle_mode_infos (idx INTEGER PRIMARY KEY, data BLOB);
";

/// Stable identity of one client thread conversation.
#[derive(Clone)]
pub(super) struct Ids {
    /// Conversation id; also the store file name and the --resume argument.
    pub cascade: String,
    pub trajectory: String,
    session: String,
}

impl Default for Ids {
    fn default() -> Self {
        Self {
            cascade: Uuid::new_v4().to_string(),
            trajectory: Uuid::new_v4().to_string(),
            session: Uuid::new_v4().to_string(),
        }
    }
}

/// One trajectory row as the CLI wrote it.
pub(super) struct Step {
    pub idx: usize,
    pub kind: i32,
    pub status: i32,
    pub planner: Option<Planner>,
    pub error: Option<String>,
}

pub(super) struct Planner {
    pub text: String,
    pub calls: Vec<Call>,
    pub usage: Option<Usage>,
}

pub(super) struct Usage {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub thoughts: i64,
    pub candidates: i64,
}

/// Create the conversation store for "pieces", the finished history of a
/// thread. Returns the number of steps written.
pub(super) fn create(
    path: &Path,
    ids: &Ids,
    workspace: &str,
    model_config: Option<&[u8]>,
    pieces: &[Piece],
) -> anyhow::Result<usize> {
    let mut db = Connection::open(path).context("create private AGY conversation")?;
    db.execute_batch(SCHEMA)?;
    let workspace_uri = url::Url::from_file_path(workspace)
        .map_err(|()| anyhow::anyhow!("invalid AGY workspace path"))?
        .to_string();
    let tx = db.transaction()?;
    tx.execute(
        "INSERT INTO trajectory_meta VALUES (?1, ?2, ?3, ?4)",
        params![
            ids.trajectory,
            ids.cascade,
            TRAJECTORY_TYPE,
            TRAJECTORY_SOURCE
        ],
    )?;
    tx.execute(
        "INSERT INTO trajectory_metadata_blob (data) VALUES (?1)",
        [metadata_blob(ids, &workspace_uri)],
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (?1, ?2, ?3, ?4)",
    )?;
    let mut calls: HashMap<String, Call> = HashMap::new();
    let mut turns: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut index = 0usize;
    for piece in pieces {
        let step = match piece {
            Piece::User { text } => {
                turns.push((index, Vec::new()));
                StepProto {
                    kind: USER_INPUT,
                    status: DONE,
                    user_input: Some(UserInput {
                        text: text.clone(),
                        query: Some(Query { text: text.clone() }),
                    }),
                    ..Default::default()
                }
            }
            Piece::Planner { text, calls: new } => {
                for call in new {
                    calls.insert(call.id.clone(), call.clone());
                }
                StepProto {
                    kind: PLANNER_RESPONSE,
                    status: DONE,
                    planner_response: Some(PlannerResponse {
                        text: text.clone(),
                        display_text: text.clone(),
                        calls: new.iter().cloned().map(tool_call).collect(),
                        stop_reason: 2,
                    }),
                    ..Default::default()
                }
            }
            Piece::ToolResult { id, output } => {
                let call = calls
                    .remove(id)
                    .context("tool result has no matching call")?;
                StepProto {
                    kind: GENERIC_TOOL,
                    status: DONE,
                    metadata: Some(StepMetadata {
                        tool_call: Some(tool_call(call)),
                        ..Default::default()
                    }),
                    generic_tool: Some(GenericTool {
                        result: Some(ToolResult {
                            output: output.clone(),
                        }),
                    }),
                    ..Default::default()
                }
            }
        };
        let kind = u8::try_from(step.kind).context("AGY step type out of range")?;
        let kinds = &mut turns
            .last_mut()
            .context("AGY history starts without a user message")?
            .1;
        kinds.push(kind);
        insert.execute(params![index as i64, step.kind, DONE, step.encode_to_vec()])?;
        index += 1;
    }
    drop(insert);
    for (turn, (_, kinds)) in turns.iter().enumerate() {
        let execution = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO executor_metadata (idx, data) VALUES (?1, ?2)",
            params![turn as i64, execution_metadata(turn, &execution)],
        )?;
        tx.execute(
            "INSERT INTO gen_metadata (idx, data, size) VALUES (?1, ?2, ?3)",
            params![
                turn as i64,
                generation_metadata(kinds, &execution, model_config),
                kinds.len() as i64
            ],
        )?;
    }
    if turns.is_empty() && model_config.is_some() {
        let execution = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO executor_metadata (idx, data) VALUES (0, ?1)",
            params![execution_metadata(0, &execution)],
        )?;
        tx.execute(
            "INSERT INTO gen_metadata (idx, data, size) VALUES (0, ?1, 0)",
            params![generation_metadata(&[], &execution, model_config)],
        )?;
    }
    tx.commit()?;
    Ok(index)
}

/// One read-only connection reused by the output tap between polls.
pub(super) struct Reader {
    db: Connection,
}

impl Reader {
    pub(super) fn open(path: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            db: open_readonly(path)?,
        })
    }

    pub(super) fn steps_since(&self, first: usize) -> anyhow::Result<Vec<Step>> {
        let mut query = self.db.prepare(
            "SELECT idx, step_type, status, step_payload, metadata FROM steps
             WHERE idx >= ?1 ORDER BY idx",
        )?;
        let rows = query.query_map(params![first as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i32>(1)?,
                row.get::<_, i32>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, Option<Vec<u8>>>(4)?,
            ))
        })?;
        let mut steps = Vec::new();
        for row in rows {
            let (idx, kind, status, payload, metadata) = row?;
            let idx = usize::try_from(idx).context("AGY step index out of range")?;
            let planner = if kind == PLANNER_RESPONSE {
                planner_view(&payload, metadata.as_deref())?
            } else {
                None
            };
            let error = if kind == ERROR_STEP {
                error_view(&payload)?
            } else {
                None
            };
            steps.push(Step {
                idx,
                kind,
                status,
                planner,
                error,
            });
        }
        Ok(steps)
    }
}

fn open_readonly(path: &Path) -> anyhow::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("open private AGY conversation")?;
    db.busy_timeout(Duration::from_secs(1))
        .context("set AGY conversation busy timeout")?;
    Ok(db)
}

/// Model configuration from the newest conversation store for `model`.
/// The CLI's context summarization hook requires it in the generator
/// metadata; a new store copies it from an existing store.
pub(super) fn generation_template(conversations: &Path, model: &str) -> Option<Vec<u8>> {
    let mut entries = std::fs::read_dir(conversations)
        .ok()?
        .flatten()
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.metadata().and_then(|meta| meta.modified()).ok());
    let mut family_match = None;
    for entry in entries.into_iter().rev() {
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("db") {
            continue;
        }
        let Ok(db) = open_readonly(&entry.path()) else {
            continue;
        };
        let Ok(mut query) = db.prepare("SELECT data FROM gen_metadata ORDER BY idx DESC LIMIT 1")
        else {
            continue;
        };
        let Ok(data) = query.query_row([], |row| row.get::<_, Vec<u8>>(0)) else {
            continue;
        };
        let Ok(view) = GenerationView::decode(&data[..]) else {
            continue;
        };
        let Some(config) = view.config else {
            continue;
        };
        let Ok(model_view) = ModelConfigView::decode(&config[..]) else {
            continue;
        };
        let Some(name) = model_view.model.as_deref() else {
            continue;
        };
        if name.eq_ignore_ascii_case(model) {
            return Some(data);
        }
        if family_match.is_none() && model_family(name) == model_family(model) {
            family_match = Some(data);
        }
    }
    family_match
}

fn model_family(model: &str) -> String {
    let lower = model.to_ascii_lowercase();
    for (suffix, _) in super::EFFORT_SUFFIXES {
        if let Some(family) = lower.strip_suffix(suffix) {
            return family.to_owned();
        }
    }
    lower
}

#[derive(Message)]
struct GenerationView {
    #[prost(bytes, optional, tag = "1")]
    prompt: Option<Vec<u8>>,
    #[prost(bytes, optional, tag = "3")]
    config: Option<Vec<u8>>,
    #[prost(bytes, optional, tag = "8")]
    timestamps: Option<Vec<u8>>,
}

#[derive(Message)]
struct ModelConfigView {
    #[prost(string, optional, tag = "28")]
    model: Option<String>,
}

#[derive(Message)]
struct PromptView {
    #[prost(int32, optional, tag = "3")]
    model_enum: Option<i32>,
    #[prost(bytes, optional, tag = "4")]
    config: Option<Vec<u8>>,
    #[prost(string, optional, tag = "19")]
    model_family: Option<String>,
    #[prost(string, optional, tag = "21")]
    model_name: Option<String>,
}

fn planner_view(payload: &[u8], metadata: Option<&[u8]>) -> anyhow::Result<Option<Planner>> {
    let step = StepProto::decode(payload)?;
    let Some(response) = step.planner_response else {
        return Ok(None);
    };
    let usage = match metadata {
        Some(metadata) => StepMetadata::decode(metadata)?.usage.map(|usage| Usage {
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            thoughts: usage.thoughts,
            candidates: usage.candidates,
        }),
        None => None,
    };
    Ok(Some(Planner {
        text: response.text,
        calls: response
            .calls
            .into_iter()
            .map(|call| {
                let signature = if call.thought_signature.is_empty() {
                    String::new()
                } else {
                    base64::engine::general_purpose::STANDARD.encode(&call.thought_signature)
                };
                Call {
                    id: call.id,
                    name: call.name,
                    args: serde_json::from_str(&call.arguments_json).unwrap_or(Value::Null),
                    signature,
                }
            })
            .collect(),
        usage,
    }))
}

fn error_view(payload: &[u8]) -> anyhow::Result<Option<String>> {
    let step = StepProto::decode(payload)?;
    let Some(detail) = step.error.and_then(|error| error.detail) else {
        return Ok(None);
    };
    let message = if detail.message.trim().is_empty() {
        detail.title
    } else {
        detail.message
    };
    Ok((!message.trim().is_empty()).then_some(message))
}

fn tool_call(call: Call) -> ToolCall {
    ToolCall {
        id: call.id,
        name: call.name,
        arguments_json: call.args.to_string(),
        thought_signature: base64::engine::general_purpose::STANDARD
            .decode(&call.signature)
            .unwrap_or_default(),
    }
}

/// Trajectory metadata in the shape the CLI writes for its default agent,
/// without the opaque server-issued field the CLI never requires.
fn metadata_blob(ids: &Ids, workspace: &str) -> Vec<u8> {
    let mut location = Vec::new();
    string::encode(1, &workspace.to_owned(), &mut location);
    bytes::encode(3, &Vec::new(), &mut location);
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut created = Vec::new();
    int64::encode(1, &(elapsed.as_secs() as i64), &mut created);
    int32::encode(2, &(elapsed.subsec_nanos() as i32), &mut created);
    let mut blob = Vec::new();
    bytes::encode(1, &location, &mut blob);
    bytes::encode(2, &created, &mut blob);
    string::encode(3, &ids.session.clone(), &mut blob);
    string::encode(6, &ids.cascade.clone(), &mut blob);
    string::encode(7, &workspace.to_owned(), &mut blob);
    string::encode(18, &PROJECT_ID.to_owned(), &mut blob);
    int32::encode(25, &2, &mut blob);
    blob
}

/// One execution (user turn) as the CLI records it.
fn execution_metadata(turn: usize, execution: &str) -> Vec<u8> {
    let mut data = Vec::new();
    int32::encode(1, &4, &mut data);
    int32::encode(2, &(turn as i32 + 1), &mut data);
    int32::encode(3, &(turn as i32 + 1), &mut data);
    string::encode(9, &execution.to_owned(), &mut data);
    data
}

/// One generation (user turn) with the step kinds it covered.
fn generation_metadata(kinds: &[u8], execution: &str, model_config: Option<&[u8]>) -> Vec<u8> {
    let mut data = Vec::new();
    bytes::encode(2, &kinds.to_vec(), &mut data);
    if let Some(config) = model_config
        && let Ok(template) = GenerationView::decode(config)
    {
        if let Some(prompt) = template.prompt
            && let Ok(view) = PromptView::decode(&prompt[..])
        {
            let mut prompt = Vec::new();
            if let Some(model_enum) = view.model_enum {
                int32::encode(3, &model_enum, &mut prompt);
            }
            if let Some(config) = view.config {
                bytes::encode(4, &config, &mut prompt);
            }
            if let Some(family) = view.model_family {
                string::encode(19, &family, &mut prompt);
            }
            if let Some(name) = view.model_name {
                string::encode(21, &name, &mut prompt);
            }
            bytes::encode(1, &prompt, &mut data);
        }
        if let Some(config) = template.config {
            bytes::encode(3, &config, &mut data);
        }
        if let Some(timestamps) = template.timestamps {
            bytes::encode(8, &timestamps, &mut data);
        }
    }
    string::encode(4, &execution.to_owned(), &mut data);
    data
}

#[derive(Message)]
struct StepProto {
    #[prost(int32, tag = "1")]
    kind: i32,
    #[prost(int32, tag = "4")]
    status: i32,
    #[prost(message, optional, tag = "5")]
    metadata: Option<StepMetadata>,
    #[prost(message, optional, tag = "19")]
    user_input: Option<UserInput>,
    #[prost(message, optional, tag = "20")]
    planner_response: Option<PlannerResponse>,
    #[prost(message, optional, tag = "140")]
    generic_tool: Option<GenericTool>,
    #[prost(message, optional, tag = "24")]
    error: Option<StepError>,
}

#[derive(Message)]
struct StepError {
    #[prost(message, optional, tag = "3")]
    detail: Option<StepErrorDetail>,
}

#[derive(Message)]
struct StepErrorDetail {
    #[prost(string, tag = "1")]
    title: String,
    #[prost(string, tag = "2")]
    message: String,
}

#[derive(Message)]
struct UserInput {
    #[prost(string, tag = "2")]
    text: String,
    #[prost(message, optional, tag = "3")]
    query: Option<Query>,
}

#[derive(Message)]
struct Query {
    #[prost(string, tag = "1")]
    text: String,
}

#[derive(Message)]
struct PlannerResponse {
    #[prost(string, tag = "1")]
    text: String,
    #[prost(message, repeated, tag = "7")]
    calls: Vec<ToolCall>,
    #[prost(string, tag = "8")]
    display_text: String,
    #[prost(int32, tag = "12")]
    stop_reason: i32,
}

#[derive(Clone, Message)]
struct ToolCall {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(string, tag = "2")]
    name: String,
    #[prost(string, tag = "3")]
    arguments_json: String,
    #[prost(bytes, tag = "7")]
    thought_signature: Vec<u8>,
}

#[derive(Message)]
struct StepMetadata {
    #[prost(message, optional, tag = "1")]
    created: Option<Timestamp>,
    #[prost(int32, tag = "3")]
    status: i32,
    #[prost(message, optional, tag = "4")]
    tool_call: Option<ToolCall>,
    #[prost(message, optional, tag = "9")]
    usage: Option<TokenUsage>,
    #[prost(string, tag = "12")]
    execution_id: String,
}

#[derive(Message)]
struct Timestamp {
    #[prost(int64, tag = "1")]
    seconds: i64,
    #[prost(int32, tag = "2")]
    nanos: i32,
}

/// Token counts the CLI stores per planner step. Field 3 counts every output
/// token; fields 9 and 10 split it into thoughts and candidates.
#[derive(Message)]
struct TokenUsage {
    #[prost(int64, tag = "2")]
    input: i64,
    #[prost(int64, tag = "3")]
    output: i64,
    #[prost(int64, tag = "5")]
    cache_read: i64,
    #[prost(int64, tag = "9")]
    thoughts: i64,
    #[prost(int64, tag = "10")]
    candidates: i64,
}

#[derive(Message)]
struct GenericTool {
    #[prost(message, optional, tag = "2")]
    result: Option<ToolResult>,
}

#[derive(Message)]
struct ToolResult {
    #[prost(string, tag = "1")]
    output: String,
}
