use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::Request;
use axum::http::uri::Authority;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::auth::{LOOPBACK_PEER_HEADER, check_gateway_auth};
use super::request_body::parse_json_with_limit;
use super::*;
use crate::plugin_host::tools::PluginTools;
use crate::plugin_host::tools::mcp::{
    Exchange, MAX_FRAME_BYTES, MCP_VERSIONS, classify, execute, rpc_error,
};

/// Caps plugin discovery and execution independently of control messages.
pub(super) const MAX_IN_FLIGHT: usize = 16;
const SESSION_HEADER: &str = "mcp-session-id";
const MAX_SESSIONS: usize = 1024;
const SESSION_IDLE: Duration = Duration::from_secs(15 * 60);

pub(super) struct Sessions {
    parsing: Semaphore,
    entries: Mutex<HashMap<uuid::Uuid, SessionEntry>>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            parsing: Semaphore::new(MAX_IN_FLIGHT),
            entries: Mutex::default(),
        }
    }
}

#[derive(PartialEq, Eq)]
struct Owner {
    loopback: bool,
    bearer: Option<String>,
    surface: Surface,
    plugin: Option<String>,
}

struct SessionEntry {
    owner: Owner,
    live: Arc<Session>,
    touched: Instant,
}

#[derive(Default)]
struct Session {
    pending: Mutex<HashMap<String, CancellationToken>>,
}

impl SessionEntry {
    fn idle(&self) -> bool {
        Arc::strong_count(&self.live) == 1
    }
}

impl Sessions {
    fn open(&self, owner: Owner) -> Option<uuid::Uuid> {
        let mut entries = self.entries.lock().ok()?;
        let now = Instant::now();
        entries
            .retain(|_, entry| now.duration_since(entry.touched) < SESSION_IDLE || !entry.idle());
        if entries.len() >= MAX_SESSIONS {
            let oldest = entries
                .iter()
                .filter(|(_, entry)| entry.idle())
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(id, _)| *id)?;
            entries.remove(&oldest);
        }
        let id = uuid::Uuid::new_v4();
        entries.insert(
            id,
            SessionEntry {
                owner,
                live: Arc::new(Session::default()),
                touched: now,
            },
        );
        Some(id)
    }

    fn get(&self, id: uuid::Uuid, owner: &Owner) -> Option<Arc<Session>> {
        let mut entries = self.entries.lock().ok()?;
        let entry = entries.get_mut(&id)?;
        if &entry.owner != owner || (entry.touched.elapsed() >= SESSION_IDLE && entry.idle()) {
            return None;
        }
        entry.touched = Instant::now();
        Some(Arc::clone(&entry.live))
    }
}

struct Pending<'a> {
    session: &'a Session,
    id: String,
    stop: CancellationToken,
}

impl<'a> Pending<'a> {
    fn register(session: &'a Session, id: &Value) -> Option<Self> {
        let id = id.to_string();
        let stop = CancellationToken::new();
        let mut pending = session.pending.lock().ok()?;
        match pending.entry(id.clone()) {
            std::collections::hash_map::Entry::Occupied(_) => None,
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(stop.clone());
                Some(Self { session, id, stop })
            }
        }
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.session
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

pub(super) async fn tools(State(state): State<AppState>, request: Request) -> Response {
    serve(state, request, None, Surface::Tools).await
}

pub(super) async fn plugin_tools(
    State(state): State<AppState>,
    Path(plugin): Path<String>,
    request: Request,
) -> Response {
    serve(state, request, Some(plugin), Surface::Tools).await
}

pub(super) async fn search(State(state): State<AppState>, request: Request) -> Response {
    serve(state, request, None, Surface::PluginSearch).await
}

pub(super) async fn plugin_search(
    State(state): State<AppState>,
    Path(plugin): Path<String>,
    request: Request,
) -> Response {
    serve(state, request, Some(plugin), Surface::PluginSearch).await
}

pub(super) async fn system_web(State(state): State<AppState>, request: Request) -> Response {
    serve(state, request, None, Surface::SystemWeb).await
}

pub(super) async fn model_web_tools(
    state: &AppState,
    parts: &axum::http::request::Parts,
) -> Result<PluginTools, GatewayError> {
    let caller = authenticate(state, parts).await?;
    Ok(PluginTools::for_http(
        state.gateway.plugins.root().to_path_buf(),
        None,
        caller.agent,
        caller.loopback,
        caller.gateway_key,
        true,
        true,
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Surface {
    Tools,
    PluginSearch,
    SystemWeb,
}

async fn serve(
    state: AppState,
    request: Request,
    selected: Option<String>,
    surface: Surface,
) -> Response {
    let deadline = state.config.request_timeout;
    let result = tokio::time::timeout(deadline, call(state, request, selected, surface)).await;
    let Ok(result) = result else {
        return StatusCode::REQUEST_TIMEOUT.into_response();
    };
    match result {
        Ok(response) => response,
        Err(GatewayError::Unauthorized) => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(json!({"error":{"message":"unauthorized"}})),
        )
            .into_response(),
        Err(error) => error.into_response(),
    }
}

async fn call(
    state: AppState,
    request: Request,
    selected: Option<String>,
    surface: Surface,
) -> Result<Response, GatewayError> {
    let (parts, body) = request.into_parts();
    let caller = authenticate(&state, &parts).await?;
    let Some(content_type) = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return Ok(StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response());
    };
    if !content_type
        .split(';')
        .next()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
    {
        return Ok(StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response());
    }
    if let Some(version) = parts.headers.get("mcp-protocol-version")
        && !version.to_str().is_ok_and(|v| MCP_VERSIONS.contains(&v))
    {
        return Err(GatewayError::BadRequest(
            "unsupported MCP protocol version".into(),
        ));
    }
    if let Some(plugin) = &selected
        && crate::plugin::validate_plugin_id(plugin).is_err()
    {
        return Err(GatewayError::BadRequest("invalid plugin id".into()));
    }
    let sessions = &state.plugin_mcp_sessions;
    let owner = Owner {
        loopback: caller.loopback,
        bearer: crate::gateway_access::bearer_token(&parts.headers)
            .map(|token| crate::plugin_host::sha256_hex(token.as_bytes())),
        surface,
        plugin: selected.clone(),
    };
    let session = if let Some(raw) = parts.headers.get(SESSION_HEADER) {
        let Some(session) = raw
            .to_str()
            .ok()
            .and_then(|v| uuid::Uuid::parse_str(v).ok())
            .and_then(|id| sessions.get(id, &owner))
        else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        Some(session)
    } else {
        None
    };
    let Ok(parsing) = sessions.parsing.try_acquire() else {
        return Ok(StatusCode::TOO_MANY_REQUESTS.into_response());
    };
    let request = match parse_json_with_limit(body, MAX_FRAME_BYTES).await {
        Err(GatewayError::Json(_)) => {
            return Ok(json_frame(rpc_error(Value::Null, -32700, "Parse error")));
        }
        result => result?,
    };
    drop(parsing);
    let root = state.gateway.plugins.root().to_path_buf();
    let reply = match classify(&request) {
        Exchange::Immediate(reply) => reply,
        Exchange::Initialize(id, reply) => {
            if session.is_some() {
                return Ok(json_frame(rpc_error(id, -32600, "MCP already initialized")));
            }
            let Some(session_id) = sessions.open(owner) else {
                return Ok(StatusCode::TOO_MANY_REQUESTS.into_response());
            };
            let mut response = json_frame(reply);
            response.headers_mut().insert(
                SESSION_HEADER,
                session_id
                    .to_string()
                    .parse()
                    .map_err(|_| GatewayError::Upstream("failed to encode MCP session".into()))?,
            );
            return Ok(response);
        }
        Exchange::Run(id, method) => {
            let Ok(_permit) = state.plugin_mcp_permits.try_acquire() else {
                return Ok(StatusCode::TOO_MANY_REQUESTS.into_response());
            };
            let tools = PluginTools::for_http(
                root,
                selected,
                caller.agent,
                caller.loopback,
                caller.gateway_key,
                !matches!(surface, Surface::Tools),
                matches!(surface, Surface::SystemWeb),
            );
            if let Some(session) = &session {
                let Some(pending) = Pending::register(session, &id) else {
                    return Ok(json_frame(rpc_error(
                        id,
                        -32600,
                        "Duplicate active request id",
                    )));
                };
                tokio::select! {
                    biased;
                    () = pending.stop.cancelled() => rpc_error(id.clone(), -32800, "Request cancelled"),
                    response = execute(&tools, id.clone(), method) => response,
                }
            } else {
                execute(&tools, id, method).await
            }
        }
        Exchange::Cancel(id) => {
            if let Some(session) = &session
                && let Some(stop) = session
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&id.to_string())
                    .cloned()
            {
                stop.cancel();
            }
            return Ok(StatusCode::ACCEPTED.into_response());
        }
        Exchange::Ignore => return Ok(StatusCode::ACCEPTED.into_response()),
    };
    Ok(json_frame(reply))
}

struct Caller {
    loopback: bool,
    gateway_key: bool,
    agent: Option<String>,
}

async fn authenticate(
    state: &AppState,
    parts: &axum::http::request::Parts,
) -> Result<Caller, GatewayError> {
    let headers = &parts.headers;
    if headers.contains_key(header::ORIGIN) {
        return Err(GatewayError::Forbidden(
            "browser origin is not allowed for plugin MCP".into(),
        ));
    }
    let loopback = headers.contains_key(LOOPBACK_PEER_HEADER)
        && !["forwarded", "x-forwarded-for", "x-forwarded-host"]
            .iter()
            .any(|header| headers.contains_key(*header))
        && loopback_authority(parts);
    let gateway_key = crate::gateway_access::bearer_token(headers)
        .and_then(|value| state.config.gateway_key_identity(value))
        .map(|(_, name)| name);
    if !loopback && gateway_key.is_none() {
        return Err(GatewayError::Unauthorized);
    }
    check_gateway_auth(state, headers).await?;
    let agent = state
        .config
        .gateway_client_keys
        .authenticate(headers)
        .map(|client| client.display_name().to_owned())
        .or_else(|| gateway_key.map(str::to_owned))
        .or_else(|| loopback.then(|| "local-mcp".to_owned()))
        .filter(|agent| {
            !agent.is_empty() && agent.len() <= 128 && !agent.chars().any(char::is_control)
        });
    Ok(Caller {
        loopback,
        gateway_key: gateway_key.is_some(),
        agent,
    })
}

fn loopback_authority(parts: &axum::http::request::Parts) -> bool {
    let host = parts
        .headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Authority>().ok());
    let url_host = parts.uri.authority();
    // HTTP/2 authority or HTTP/1 Host, requiring both to agree when both occur.
    if let (Some(host), Some(url)) = (&host, url_host)
        && host != url
    {
        return false;
    }
    host.as_ref().or(url_host).is_some_and(|authority| {
        let host = authority.host();
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.to_canonical().is_loopback())
    })
}

fn json_frame(response: Value) -> Response {
    match serde_json::to_vec(&response) {
        Ok(bytes) if bytes.len() <= MAX_FRAME_BYTES => {
            ([(header::CONTENT_TYPE, "application/json")], bytes).into_response()
        }
        _ => Json(rpc_error(
            response["id"].clone(),
            -32000,
            "MCP output frame too large",
        ))
        .into_response(),
    }
}
