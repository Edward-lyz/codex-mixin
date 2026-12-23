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
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde_json::Value;
use uuid::Uuid;

use super::fingerprint::{Call, Media as PieceMedia, Piece};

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
/// Generation metadata top-level prompt field.
const PROMPT_FIELD: u32 = 1;
/// Prompt sub-field carrying the chat model family.
const CHAT_MODEL_FIELD: u32 = 19;
/// Protobuf wire type for length-delimited fields.
const WIRE_LENGTH_DELIMITED: u8 = 2;
/// Lock wait while patching metadata beside the live CLI process.
const METADATA_BUSY_TIMEOUT: Duration = Duration::from_secs(1);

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
    pieces: &[Piece],
    upload_dir: &Path,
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
    let mut turns: Vec<(String, usize, usize)> = Vec::new();
    let mut generations: Vec<(Vec<u8>, String)> = Vec::new();
    let mut current_execution: Option<String> = None;
    let mut index = 0usize;
    let mut upload_index = 0usize;
    for piece in pieces {
        let step = match piece {
            Piece::User { text, media } => StepProto {
                kind: USER_INPUT,
                status: DONE,
                user_input: Some(UserInput {
                    text: text.clone(),
                    query: Some(Query { text: text.clone() }),
                    media: user_media(media, upload_dir, &mut upload_index)?,
                }),
                ..Default::default()
            },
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
            Piece::ToolResult { id, output, media } => {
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
                            media: media.iter().map(media_message).collect(),
                        }),
                    }),
                    ..Default::default()
                }
            }
        };
        match piece {
            Piece::User { .. } => {
                let execution = Uuid::new_v4().to_string();
                current_execution = Some(execution.clone());
                turns.push((execution, 0, index));
            }
            Piece::Planner { .. } => {
                let execution = current_execution
                    .clone()
                    .context("AGY history starts without a user message")?;
                generations.push((Vec::new(), execution));
                let indices = &mut generations
                    .last_mut()
                    .context("AGY generation has no step")?
                    .0;
                encode_varint(index as u64, indices);
                if let Some(turn) = turns.last_mut() {
                    turn.1 += 1;
                    turn.2 = index;
                }
            }
            Piece::ToolResult { .. } => {
                let indices = &mut generations
                    .last_mut()
                    .context("AGY tool result has no planner response")?
                    .0;
                encode_varint(index as u64, indices);
                if let Some(turn) = turns.last_mut() {
                    turn.2 = index;
                }
            }
        }
        insert.execute(params![index as i64, step.kind, DONE, step.encode_to_vec()])?;
        index += 1;
    }
    drop(insert);
    for (turn, (execution, generations, last_step)) in turns.iter().enumerate() {
        tx.execute(
            "INSERT INTO executor_metadata (idx, data) VALUES (?1, ?2)",
            params![
                turn as i64,
                execution_metadata(execution, *generations, *last_step)
            ],
        )?;
    }
    for (generation, (indices, execution)) in generations.iter().enumerate() {
        tx.execute(
            "INSERT INTO gen_metadata (idx, data, size) VALUES (?1, ?2, 0)",
            params![generation as i64, generation_metadata(indices, execution)],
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
    db.busy_timeout(METADATA_BUSY_TIMEOUT)
        .context("set AGY conversation busy timeout")?;
    Ok(db)
}

/// Ensure every generation metadata row carries the chat model family the CLI
/// stores in prompt field 19. Some intermediate generations omit it, and the
/// checkpointer refuses to summarize without it.
pub(super) fn ensure_model_family(database: &Path, family: &str) -> anyhow::Result<()> {
    let mut db = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .context("open private AGY conversation")?;
    db.busy_timeout(METADATA_BUSY_TIMEOUT)
        .context("set AGY conversation busy timeout")?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("begin AGY generation metadata transaction")?;
    let rows = {
        let mut query = tx
            .prepare("SELECT idx, data FROM gen_metadata ORDER BY idx")
            .context("read AGY generation metadata")?;
        query
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .context("read AGY generation metadata")?
            .collect::<Result<Vec<_>, _>>()
            .context("read AGY generation metadata")?
    };
    if rows.is_empty() {
        tx.commit().context("commit AGY generation metadata")?;
        return Ok(());
    }
    let mut native_family: Option<String> = None;
    for (_, data) in &rows {
        let Some(ranges) = field_ranges(data) else {
            continue;
        };
        for (field, wire, start, end) in &ranges {
            if *field != PROMPT_FIELD || *wire != WIRE_LENGTH_DELIMITED {
                continue;
            }
            let Some(prompt) = length_delimited(data, *start, *end) else {
                continue;
            };
            if let Some(existing) = chat_model(prompt) {
                native_family = Some(existing.to_owned());
            }
        }
    }
    let family = native_family.as_deref().unwrap_or(family);
    for (idx, data) in &rows {
        let Some(ranges) = field_ranges(data) else {
            continue;
        };
        let prompt = ranges
            .iter()
            .find(|(field, wire, _, _)| *field == PROMPT_FIELD && *wire == WIRE_LENGTH_DELIMITED)
            .and_then(|(_, _, start, end)| length_delimited(data, *start, *end));
        if let Some(prompt) = prompt
            && chat_model(prompt).is_some()
        {
            continue;
        }
        let patched = match prompt {
            Some(prompt) => {
                let Some(prompt_ranges) = field_ranges(prompt) else {
                    continue;
                };
                let mut patched = Vec::with_capacity(prompt.len() + family.len() + 4);
                let mut inserted = false;
                for (field, _wire, start, end) in &prompt_ranges {
                    if !inserted && *field > CHAT_MODEL_FIELD {
                        string::encode(CHAT_MODEL_FIELD, &family.to_owned(), &mut patched);
                        inserted = true;
                    }
                    patched.extend_from_slice(&prompt[*start..*end]);
                }
                if !inserted {
                    string::encode(CHAT_MODEL_FIELD, &family.to_owned(), &mut patched);
                }
                patched
            }
            None => {
                let mut prompt = Vec::new();
                string::encode(CHAT_MODEL_FIELD, &family.to_owned(), &mut prompt);
                prompt
            }
        };
        let mut new_data = Vec::with_capacity(data.len() + family.len() + 8);
        let mut wrote_prompt = false;
        for (field, wire, start, end) in &ranges {
            if *field == PROMPT_FIELD && *wire == WIRE_LENGTH_DELIMITED && !wrote_prompt {
                bytes::encode(PROMPT_FIELD, &patched, &mut new_data);
                wrote_prompt = true;
            } else {
                new_data.extend_from_slice(&data[*start..*end]);
            }
        }
        if !wrote_prompt {
            bytes::encode(PROMPT_FIELD, &patched, &mut new_data);
        }
        tx.execute(
            "UPDATE gen_metadata SET data = ?1 WHERE idx = ?2",
            params![new_data, idx],
        )
        .context("update AGY generation metadata")?;
    }
    tx.commit().context("commit AGY generation metadata")?;
    Ok(())
}

fn chat_model(prompt: &[u8]) -> Option<&str> {
    let ranges = field_ranges(prompt)?;
    ranges.iter().find_map(|(field, wire, start, end)| {
        if *field == CHAT_MODEL_FIELD && *wire == WIRE_LENGTH_DELIMITED {
            std::str::from_utf8(length_delimited(prompt, *start, *end)?).ok()
        } else {
            None
        }
    })
}

fn read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(*pos)?;
        *pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

fn field_ranges(data: &[u8]) -> Option<Vec<(u32, u8, usize, usize)>> {
    let mut ranges = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let start = pos;
        let key = read_varint(data, &mut pos)?;
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match wire {
            0 => {
                read_varint(data, &mut pos)?;
            }
            1 => {
                pos = pos.checked_add(8)?;
                if pos > data.len() {
                    return None;
                }
            }
            2 => {
                let len = usize::try_from(read_varint(data, &mut pos)?).ok()?;
                pos = pos.checked_add(len)?;
                if pos > data.len() {
                    return None;
                }
            }
            5 => {
                pos = pos.checked_add(4)?;
                if pos > data.len() {
                    return None;
                }
            }
            _ => return None,
        }
        ranges.push((field, wire, start, pos));
    }
    Some(ranges)
}

fn length_delimited(data: &[u8], start: usize, end: usize) -> Option<&[u8]> {
    let mut pos = start;
    let key = read_varint(data, &mut pos)?;
    if key & 7 != u64::from(WIRE_LENGTH_DELIMITED) {
        return None;
    }
    let len = usize::try_from(read_varint(data, &mut pos)?).ok()?;
    let value_start = pos;
    let value_end = value_start.checked_add(len)?;
    if value_end != end {
        return None;
    }
    data.get(value_start..value_end)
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
fn execution_metadata(execution: &str, generations: usize, last_step: usize) -> Vec<u8> {
    let mut data = Vec::new();
    int32::encode(1, &4, &mut data);
    int32::encode(2, &(generations as i32), &mut data);
    int32::encode(3, &(last_step as i32), &mut data);
    string::encode(9, &execution.to_owned(), &mut data);
    data
}

/// One generation (planner response and its tool steps) with the packed step
/// indices it covered.
fn generation_metadata(indices: &[u8], execution: &str) -> Vec<u8> {
    let mut data = Vec::new();
    bytes::encode(2, &indices.to_vec(), &mut data);
    string::encode(4, &execution.to_owned(), &mut data);
    data
}

fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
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
    /// Images the CLI itself would attach from a clipboard paste (field 9 in
    /// a user input step).
    #[prost(message, repeated, tag = "9")]
    media: Vec<Media>,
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
    #[prost(message, repeated, tag = "4")]
    media: Vec<Media>,
}

#[derive(Message)]
struct Media {
    #[prost(string, tag = "1")]
    mime_type: String,
    #[prost(bytes, tag = "2")]
    data: Vec<u8>,
    /// `file` for a user upload; empty for a tool-result image.
    #[prost(string, tag = "4")]
    source: String,
    /// Uploaded copy's path for a user image; empty for a tool-result image.
    #[prost(string, tag = "5")]
    path: String,
    #[prost(message, optional, tag = "23")]
    metadata: Option<MediaMetadata>,
}

#[derive(Message)]
struct MediaMetadata {
    #[prost(int64, tag = "2")]
    size: i64,
    #[prost(int32, tag = "3")]
    width: i32,
    #[prost(int32, tag = "4")]
    height: i32,
}

fn media_message(image: &PieceMedia) -> Media {
    let (width, height) = image_dimensions(&image.data).unwrap_or((0, 0));
    Media {
        mime_type: image.mime_type.clone(),
        data: image.data.clone(),
        source: String::new(),
        path: String::new(),
        metadata: Some(MediaMetadata {
            size: image.data.len() as i64,
            width,
            height,
        }),
    }
}

/// User-attached images. The CLI stores them on the user input step (field
/// 9) and keeps a copy under `<brain>/<cascade>/.user_uploaded`, so mirror
/// its own clipboard upload layout (`source=file`, a path, size metadata).
fn user_media(
    images: &[PieceMedia],
    upload_dir: &Path,
    upload_index: &mut usize,
) -> anyhow::Result<Vec<Media>> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    crate::platform::ensure_owner_only_dir(upload_dir)
        .with_context(|| format!("create {}", upload_dir.display()))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    let mut out = Vec::with_capacity(images.len());
    for image in images {
        let path = upload_dir.join(format!(
            "uploaded_media_{}_{stamp}.{}",
            *upload_index,
            media_extension(&image.mime_type)
        ));
        *upload_index += 1;
        crate::platform::write_owner_only(&path, &image.data)
            .with_context(|| format!("write {}", path.display()))?;
        let (width, height) = image_dimensions(&image.data).unwrap_or((0, 0));
        out.push(Media {
            mime_type: image.mime_type.clone(),
            data: image.data.clone(),
            source: "file".to_owned(),
            path: path.to_string_lossy().into_owned(),
            metadata: Some(MediaMetadata {
                size: image.data.len() as i64,
                width,
                height,
            }),
        });
    }
    Ok(out)
}

/// Extensions for the media types AGY accepts for a pasted upload.
fn media_extension(mime_type: &str) -> &'static str {
    match mime_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        "image/svg+xml" => "svg",
        _ => "bin",
    }
}
/// Read the pixel size from the formats native screenshot tools return.
fn image_dimensions(data: &[u8]) -> Option<(i32, i32)> {
    if data.len() >= 24 && data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        let width = i32::try_from(u32::from_be_bytes(data[16..20].try_into().ok()?)).ok()?;
        let height = i32::try_from(u32::from_be_bytes(data[20..24].try_into().ok()?)).ok()?;
        return Some((width, height));
    }
    if data.len() >= 10 && data.starts_with(b"GIF8") {
        let width = i32::from(u16::from_le_bytes(data[6..8].try_into().ok()?));
        let height = i32::from(u16::from_le_bytes(data[8..10].try_into().ok()?));
        return Some((width, height));
    }
    if data.len() >= 4 && data.starts_with(&[0xff, 0xd8]) {
        let mut index = 2usize;
        while index + 9 <= data.len() {
            if data[index] != 0xff {
                index += 1;
                continue;
            }
            let marker = data[index + 1];
            if marker == 0xd8 || marker == 0xd9 {
                index += 2;
                continue;
            }
            let length = usize::from(u16::from_be_bytes(
                data[index + 2..index + 4].try_into().ok()?,
            ));
            if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                let height = i32::from(u16::from_be_bytes(
                    data[index + 5..index + 7].try_into().ok()?,
                ));
                let width = i32::from(u16::from_be_bytes(
                    data[index + 7..index + 9].try_into().ok()?,
                ));
                return Some((width, height));
            }
            index = index.checked_add(length.max(2))?;
        }
    }
    if data.len() >= 30
        && data.starts_with(b"RIFF")
        && &data[8..12] == b"WEBP"
        && &data[12..16] == b"VP8X"
    {
        let width =
            1 + i32::from(data[24]) + (i32::from(data[25]) << 8) + (i32::from(data[26]) << 16);
        let height =
            1 + i32::from(data[27]) + (i32::from(data[28]) << 8) + (i32::from(data[29]) << 16);
        return Some((width, height));
    }
    None
}
