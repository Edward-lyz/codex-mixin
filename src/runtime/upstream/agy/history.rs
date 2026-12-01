//! The AGY CLI 1.5 trajectory store (SQLite user_version 1). AGY itself
//! loads these rows through --resume. Only the fields needed for replay are
//! written, so the CLI supplies defaults for its own executor settings.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, ensure};
use base64::Engine;
use prost::Message;
use prost::encoding::{bool, bytes, string};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{AGENT, MCP_SERVER};
use crate::protocol::gemini::SKIP_THOUGHT_SIGNATURE_VALIDATOR;

const USER_INPUT: i32 = 14;
const PLANNER_RESPONSE: i32 = 15;
const GENERIC_TOOL: i32 = 132;
const DONE: i32 = 3;
const CALL_MCP_TOOL: &str = "call_mcp_tool";
const CONTINUE_PROMPT: &str = "Continue from where the conversation above left off.";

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

#[derive(Message)]
struct Step {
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
    #[prost(message, optional, tag = "4")]
    tool_call: Option<ToolCall>,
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

pub(super) fn write(
    path: &Path,
    session: Uuid,
    agent_file: &Path,
    request: &Value,
    tools: &[Value],
) -> anyhow::Result<(String, usize)> {
    let contents = request["contents"]
        .as_array()
        .context("missing Gemini history")?;
    let mut system = content_text(&request["systemInstruction"]);
    if !tools.is_empty() {
        use std::fmt::Write;
        write!(
            system,
            "\n\nThe client executes these tools. Use call_mcp_tool with ServerName {MCP_SERVER}, the tool's name as ToolName, and its input as Arguments. Tool schemas: {}",
            serde_json::to_string(tools)?,
        )?;
    }
    let session = session.to_string();
    let mut db = Connection::open(path).context("open private AGY conversation")?;
    db.execute_batch(SCHEMA)?;
    let tx = db.transaction()?;
    // Local Cascade trajectory (4), Antigravity CLI source (17).
    tx.execute(
        "INSERT INTO trajectory_meta VALUES (?1, ?2, 4, 17)",
        params![Uuid::new_v4().to_string(), session],
    )?;
    tx.execute(
        "INSERT INTO trajectory_metadata_blob (data) VALUES (?1)",
        [trajectory_settings(&session, &system, agent_file)?],
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (?1, ?2, ?3, ?4)",
    )?;
    let mut pending = HashMap::new();
    let mut index = 0;
    let mut latest = CONTINUE_PROMPT.to_owned();
    for (position, content) in contents.iter().enumerate() {
        if position + 1 == contents.len()
            && content["role"] == "user"
            && content["parts"]
                .as_array()
                .is_some_and(|parts| parts.iter().all(|part| part["text"].is_string()))
        {
            latest = content_text(content);
            continue;
        }
        for step in content_steps(content, &mut pending)? {
            insert.execute(params![index, step.kind, DONE, step.encode_to_vec()])?;
            index += 1;
        }
    }
    ensure!(pending.is_empty(), "AGY history is missing a tool result");
    drop(insert);
    tx.commit()?;
    Ok((latest, index))
}

fn content_text(content: &Value) -> String {
    content["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn content_steps(
    content: &Value,
    pending: &mut HashMap<String, ToolCall>,
) -> anyhow::Result<Vec<Step>> {
    let parts = content["parts"]
        .as_array()
        .context("missing Gemini history parts")?;
    let text = content_text(content);
    if content["role"] == "model" {
        let calls = parts
            .iter()
            .filter(|part| part.get("functionCall").is_some())
            .map(history_call)
            .collect::<anyhow::Result<Vec<_>>>()?;
        for call in &calls {
            ensure!(
                pending.insert(call.id.clone(), call.clone()).is_none(),
                "duplicate tool call ID in AGY history"
            );
        }
        return Ok(vec![Step {
            kind: PLANNER_RESPONSE,
            status: DONE,
            planner_response: Some(PlannerResponse {
                display_text: text.clone(),
                text,
                calls,
                stop_reason: 2,
            }),
            ..Default::default()
        }]);
    }
    let mut steps = Vec::new();
    for result in parts.iter().filter_map(|part| part.get("functionResponse")) {
        let id = result["id"]
            .as_str()
            .context("missing AGY tool result ID")?;
        let call = pending
            .remove(id)
            .context("AGY tool result has no matching call")?;
        steps.push(Step {
            kind: GENERIC_TOOL,
            status: DONE,
            metadata: Some(StepMetadata {
                tool_call: Some(call),
            }),
            generic_tool: Some(GenericTool {
                result: Some(ToolResult {
                    output: result["response"]["output"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| result["response"].to_string()),
                }),
            }),
            ..Default::default()
        });
    }
    if !text.is_empty() {
        steps.push(Step {
            kind: USER_INPUT,
            status: DONE,
            user_input: Some(UserInput {
                text: text.clone(),
                query: Some(Query { text }),
            }),
            ..Default::default()
        });
    }
    Ok(steps)
}

fn history_call(part: &Value) -> anyhow::Result<ToolCall> {
    let call = &part["functionCall"];
    let signature = part["thoughtSignature"]
        .as_str()
        .filter(|signature| *signature != SKIP_THOUGHT_SIGNATURE_VALIDATOR)
        .and_then(|signature| {
            base64::engine::general_purpose::STANDARD
                .decode(signature)
                .ok()
        })
        .unwrap_or_default();
    Ok(ToolCall {
        id: call["id"]
            .as_str()
            .context("missing AGY tool call ID")?
            .to_owned(),
        name: CALL_MCP_TOOL.to_owned(),
        arguments_json: json!({
            "ServerName": MCP_SERVER, "ToolName": call["name"],
            "Arguments": call["args"],
        })
        .to_string(),
        thought_signature: signature,
    })
}

/// Recover the complete call batch, including native IDs and signatures. The
/// CLI commits the planner response before it dispatches any MCP call.
pub(super) fn model_calls(path: &Path, first_live_step: usize) -> anyhow::Result<Vec<Value>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_secs(1))?;
    let payload: Vec<u8> = db.query_row(
        "SELECT step_payload FROM steps
         WHERE idx >= ?1 AND step_type = ?2 ORDER BY idx DESC LIMIT 1",
        params![first_live_step, PLANNER_RESPONSE],
        |row| row.get(0),
    )?;
    let step = Step::decode(payload.as_slice())?;
    let plan = step.planner_response.context("missing AGY planning step")?;
    ensure!(
        !plan.calls.is_empty(),
        "AGY planning step has no tool calls"
    );
    plan.calls.into_iter().map(call_part).collect()
}

fn call_part(call: ToolCall) -> anyhow::Result<Value> {
    ensure!(
        call.name == CALL_MCP_TOOL,
        "AGY requested an unmanaged tool"
    );
    let wrapper: Value = serde_json::from_str(&call.arguments_json)?;
    ensure!(
        wrapper["ServerName"] == MCP_SERVER,
        "AGY requested an unmanaged MCP server"
    );
    let name = wrapper["ToolName"]
        .as_str()
        .context("missing AGY MCP tool name")?;
    let args = wrapper["Arguments"]
        .as_object()
        .context("missing AGY MCP arguments")?;
    let mut part = json!({"functionCall":{"id":call.id,"name":name,"args":args}});
    if !call.thought_signature.is_empty() {
        part["thoughtSignature"] =
            json!(base64::engine::general_purpose::STANDARD.encode(call.thought_signature));
    }
    Ok(part)
}

/// A resumed CLI restores its main agent from trajectory metadata. Supplying
/// --agent alone would restore the default agent and expose its built-in tools.
fn trajectory_settings(session: &str, system: &str, agent_file: &Path) -> anyhow::Result<Vec<u8>> {
    let file = url::Url::from_file_path(agent_file)
        .map_err(|()| anyhow::anyhow!("invalid AGY agent path"))?;

    let mut section = Vec::new();
    string::encode(1, &"System Prompt".to_owned(), &mut section);
    string::encode(2, &system.to_owned(), &mut section);
    let mut instruction = Vec::new();
    bytes::encode(1, &section, &mut instruction);
    let mut prompts = Vec::new();
    bytes::encode(2, &instruction, &mut prompts);

    // These oneof flags replace default prompt components, skills, and tools
    // with the explicit agent configuration.
    let mut restrictions = Vec::new();
    bytes::encode(1, &vec![0x10, 0x01], &mut restrictions);
    for field in [2, 4, 7, 9] {
        bytes::encode(field, &vec![0x08, 0x01], &mut restrictions);
    }
    string::encode(8, &file.to_string(), &mut restrictions);

    let mut agent_config = Vec::new();
    bytes::encode(1, &prompts, &mut agent_config);
    bytes::encode(4, &restrictions, &mut agent_config);
    let mut run_config = Vec::new();
    bytes::encode(18, &agent_config, &mut run_config);
    let mut agent = Vec::new();
    string::encode(1, &AGENT.to_owned(), &mut agent);
    bytes::encode(7, &run_config, &mut agent);
    bool::encode(13, &true, &mut agent);
    let mut trajectory = Vec::new();
    bytes::encode(4, &agent, &mut trajectory);
    string::encode(6, &session.to_owned(), &mut trajectory);
    bytes::encode(10, &run_config, &mut trajectory);
    Ok(trajectory)
}
