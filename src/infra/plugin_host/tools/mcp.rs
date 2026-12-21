use serde_json::{Value, json};

use super::PluginTools;

pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
// A client-supplied id is echoed in every response, including frame-limit errors.
const MAX_ID_BYTES: usize = 128;
pub(crate) const MCP_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub enum Exchange<'a> {
    Immediate(Value),
    Initialize(Value, Value),
    Ignore,
    Cancel(&'a Value),
    Run(Value, Request),
}

pub enum Request {
    List,
    Call { name: String, arguments: Value },
}

pub fn classify(request: &Value) -> Exchange<'_> {
    let id = request.get("id");
    let method = request["method"].as_str();
    if request["jsonrpc"] != "2.0" || method.is_none() || id.is_some_and(|id| !valid_id(id)) {
        return Exchange::Immediate(rpc_error(Value::Null, -32600, "Invalid request"));
    }
    let Some(id) = id.cloned() else {
        return match method {
            Some("notifications/cancelled") => request["params"]
                .get("requestId")
                .filter(|id| valid_id(id))
                .map_or(Exchange::Ignore, Exchange::Cancel),
            _ => Exchange::Ignore,
        };
    };
    match method {
        Some("initialize") => {
            let Some(version) = request["params"]["protocolVersion"].as_str() else {
                return Exchange::Immediate(rpc_error(id, -32602, "Expected protocolVersion"));
            };
            let version = if MCP_VERSIONS.contains(&version) {
                version
            } else {
                MCP_VERSIONS[0]
            };
            Exchange::Initialize(
                id.clone(),
                rpc_result(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name":"codex-mixin-plugin-tools","version":env!("CARGO_PKG_VERSION")}
                    }),
                ),
            )
        }
        Some("ping") => Exchange::Immediate(rpc_result(id, json!({}))),
        Some("tools/list") => Exchange::Run(id, Request::List),
        Some("tools/call") => {
            let params = &request["params"];
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match params["name"].as_str() {
                Some(name) if arguments.is_object() => Exchange::Run(
                    id,
                    Request::Call {
                        name: name.to_owned(),
                        arguments,
                    },
                ),
                _ => Exchange::Immediate(rpc_error(
                    id,
                    -32602,
                    "Expected a tool name and object arguments",
                )),
            }
        }
        _ => Exchange::Immediate(rpc_error(id, -32601, "Method not found")),
    }
}

fn valid_id(id: &Value) -> bool {
    id.as_str().is_some_and(|id| id.len() <= MAX_ID_BYTES) || id.is_i64() || id.is_u64()
}

pub async fn execute(tools: &PluginTools, id: Value, request: Request) -> Value {
    match request {
        Request::List => match tools.list().await {
            Ok(result) => rpc_result(id, result),
            Err(_) => rpc_error(id, -32000, "Plugin tool discovery failed"),
        },
        Request::Call { name, arguments } => match tools.call(&name, arguments).await {
            Ok(Some(result)) => rpc_result(id, result),
            Ok(None) => rpc_error(id, -32602, "Unknown plugin tool"),
            Err(error) => {
                let code = error
                    .downcast_ref::<crate::plugin::negotiation::RpcFault>()
                    .map_or("unavailable", |fault| fault.code.as_str());
                rpc_result(
                    id,
                    json!({"isError":true,"content":[
                        {"type":"text","text":format!("Plugin tool call failed: {code}")}
                    ]}),
                )
            }
        },
    }
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

pub fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
