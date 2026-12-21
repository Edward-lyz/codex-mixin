use std::collections::BTreeMap;

use anyhow::{Context, ensure};
use clap::{Args, Subcommand, ValueEnum};
use codex_mixin::application::native_plugins::{HttpAccess, PluginTools, set_tool_http_access};
use codex_mixin::plugin_host::tools::WebRoutes;
use codex_mixin::plugin_host::tools::mcp::{
    Exchange, MAX_FRAME_BYTES, classify, execute, rpc_error,
};
use futures_util::{
    StreamExt,
    future::{AbortHandle, Abortable},
    stream::FuturesUnordered,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

// Match the sidecar frame limit so a local client cannot send unbounded lines.
// Pending MCP requests are bounded independently of each plugin's own RPC queue.
const MAX_PENDING: usize = 16;

#[derive(Debug, Args)]
pub(in crate::cli) struct ToolsArgs {
    /// Restrict this invocation to the named plugin. Repeat to allow several.
    #[arg(long = "plugin", global = true)]
    plugins: Vec<String>,
    /// Optional caller label forwarded to the sidecar.
    #[arg(long, global = true)]
    agent: Option<String>,
    /// Use the gateway's selected web_search and web_fetch services.
    #[arg(long, global = true)]
    system_web: bool,
    #[command(subcommand)]
    operation: ToolsCommand,
}

#[derive(Debug, Subcommand)]
enum ToolsCommand {
    /// List enabled tools and their JSON Schemas.
    List,
    /// Invoke one tool by its catalog name.
    Call {
        name: String,
        #[arg(long, default_value = "{}")]
        arguments_json: String,
    },
    /// Serve Model Context Protocol over stdin/stdout.
    Mcp,
    /// Allow explicit HTTP MCP access to an installed plugin.
    HttpAccess {
        id: String,
        access: HttpAccessArg,
        /// Set the plugin's UTC-day limit for HTTP calls.
        #[arg(long)]
        daily_calls: Option<u32>,
    },
    /// Show or replace the ordered system web search and page-reader lists.
    WebRoutes {
        /// Search provider PLUGIN:ID, in priority order. Repeat to add fallbacks.
        #[arg(long, conflicts_with = "clear")]
        search: Vec<String>,
        /// Page reader PLUGIN:ID, in priority order. Repeat to add fallbacks.
        #[arg(long, conflicts_with = "clear")]
        reader: Vec<String>,
        /// Clear both lists.
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum HttpAccessArg {
    Off,
    Loopback,
    GatewayKey,
}

pub(super) async fn run(args: ToolsArgs) -> anyhow::Result<()> {
    let tools = PluginTools::new(args.plugins, args.agent)?.with_system_web(args.system_web);
    match args.operation {
        ToolsCommand::List => super::print_json(&tools.list().await?),
        ToolsCommand::Call {
            name,
            arguments_json,
        } => {
            let arguments =
                serde_json::from_str(&arguments_json).context("parse --arguments-json")?;
            let result = tools
                .call(&name, arguments)
                .await?
                .context("unknown plugin tool")?;
            super::print_json(&result)
        }
        ToolsCommand::Mcp => serve(&tools).await,
        ToolsCommand::HttpAccess {
            id,
            access,
            daily_calls,
        } => {
            let access = match access {
                HttpAccessArg::Off => HttpAccess::Off,
                HttpAccessArg::Loopback => HttpAccess::Loopback,
                HttpAccessArg::GatewayKey => HttpAccess::GatewayKey,
            };
            let daily_calls = set_tool_http_access(&id, access, daily_calls)?;
            super::print_json(&json!({"id":id,"http_access":access,"daily_calls":daily_calls}))
        }
        ToolsCommand::WebRoutes {
            search,
            reader,
            clear,
        } => {
            let routes = WebRoutes { search, reader };
            if clear || !routes.search.is_empty() || !routes.reader.is_empty() {
                return super::print_json(&tools.set_web_routes(routes).await?);
            }
            super::print_json(&tools.web_routes().await?)
        }
    }
}

async fn serve(tools: &PluginTools) -> anyhow::Result<()> {
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    let mut frame = Vec::new();
    let mut requests = FuturesUnordered::new();
    let mut pending = BTreeMap::<String, AbortHandle>::new();
    let mut initialized = false;
    loop {
        let response = tokio::select! {
            result = requests.next(), if !requests.is_empty() => {
                let Some((key, result)) = result else { continue };
                pending.remove(&key);
                let Ok(response) = result else {continue};
                response
            }
            line = read_frame(&mut stdin, &mut frame) => {
                if !line? {
                    return Ok(());
                }
                let request = serde_json::from_slice::<Value>(&frame);
                frame.clear();
                let Ok(request) = request else {
                    write_frame(&mut stdout, rpc_error(Value::Null, -32700, "Parse error")).await?;
                    continue;
                };
                let (id, method) = match classify(&request) {
                    Exchange::Immediate(result) => {
                        write_frame(&mut stdout, result).await?;
                        continue;
                    }
                    Exchange::Initialize(id, result) => {
                        let response = if initialized {
                            rpc_error(id, -32600, "MCP already initialized")
                        } else {
                            initialized = true;
                            result
                        };
                        write_frame(&mut stdout, response).await?;
                        continue;
                    }
                    Exchange::Ignore => continue,
                    Exchange::Cancel(id) => {
                        if let Some(handle) = pending.get(&id.to_string()) {
                            handle.abort();
                        }
                        continue;
                    }
                    Exchange::Run(id, method) if initialized => (id, method),
                    Exchange::Run(id, _) => {
                        write_frame(&mut stdout, rpc_error(id, -32002, "MCP initialization required")).await?;
                        continue;
                    }
                };
                let key = id.to_string();
                if pending.len() >= MAX_PENDING || pending.contains_key(&key) {
                    rpc_error(id, -32000, "MCP request limit or duplicate request id")
                } else {
                    let (abort, registration) = AbortHandle::new_pair();
                    pending.insert(key.clone(), abort);
                    requests.push(async move {
                        let response = Abortable::new(execute(tools, id, method), registration).await;
                        (key, response)
                    });
                    continue;
                }
            }
        };
        write_frame(&mut stdout, response).await?;
    }
}

async fn read_frame(
    input: &mut (impl AsyncBufRead + Unpin),
    frame: &mut Vec<u8>,
) -> anyhow::Result<bool> {
    loop {
        let available = input.fill_buf().await?;
        if available.is_empty() {
            return Ok(!frame.is_empty());
        }
        let newline = available.iter().position(|&byte| byte == b'\n');
        let take = newline.map_or(available.len(), |pos| pos + 1);
        ensure!(
            frame.len() + take <= MAX_FRAME_BYTES,
            "MCP input frame too large"
        );
        frame.extend_from_slice(&available[..take]);
        input.consume(take);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

async fn write_frame(
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
    response: Value,
) -> anyhow::Result<()> {
    let mut line = serde_json::to_vec(&response)?;
    if line.len() >= MAX_FRAME_BYTES {
        line = serde_json::to_vec(&rpc_error(
            response["id"].clone(),
            -32000,
            "MCP output frame too large",
        ))?;
    }
    line.push(b'\n');
    output.write_all(&line).await?;
    output.flush().await?;
    Ok(())
}
