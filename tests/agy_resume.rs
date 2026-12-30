//! The personal AGY provider runs through the CLI's terminal UI: Mixin writes
//! the client history into AGY's conversation store, submits the latest user
//! input through the PTY, and streams the planner rows the CLI writes back.
//! These tests stand in a fake TUI \`agy\` on \`PATH\` that speaks the same store
//! protocol and calls the loopback tool bridge.

#![cfg(unix)]

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};

mod common;
use common::Gateway;

const MODEL: &str = "gemini-3.8-flash-high";
const AGY_CLIENT_KEY: &str = "agy-client-fixture-key";
static GATEWAY_START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const FAKE_AGY: &str = r#"#!/usr/bin/env python3
import json, os, sqlite3, sys, termios, tty, time, urllib.request

def varint(n):
    out = bytearray()
    while True:
        b = n & 0x7f
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)

def fbytes(num, data):
    return varint((num << 3) | 2) + varint(len(data)) + data

def fvarint(num, value):
    return varint(num << 3) + varint(value)

def fstr(num, text):
    return fbytes(num, text.encode())

def user_payload(text):
    ui = fstr(2, text) + fbytes(3, fstr(1, text))
    return fvarint(1, 14) + fvarint(4, 3) + fbytes(19, ui)

def planner_payload(text, calls, done):
    pr = fstr(1, text) + fstr(8, text) + fvarint(12, 2)
    for cid, name, args in calls:
        tc = fstr(1, cid) + fstr(2, name) + fstr(3, json.dumps(args))
        pr += fbytes(7, tc)
    return fvarint(1, 15) + fvarint(4, 3 if done else 8) + fbytes(20, pr)

def usage_meta(inp, out, cached, thoughts, candidates):
    usage = (fvarint(2, inp) + fvarint(3, out) + fvarint(5, cached)
             + fvarint(9, thoughts) + fvarint(10, candidates))
    return fbytes(9, usage)

def tool_payload(cid, name, args, output):
    tc = fstr(1, cid) + fstr(2, name) + fstr(3, json.dumps(args))
    generic = fbytes(2, fstr(1, output))
    return fvarint(1, 132) + fvarint(4, 3) + fbytes(140, generic), fbytes(5, fbytes(4, tc))

args = sys.argv[1:]
if args == ["--version"]:
    print("1.6.2")
    sys.exit(0)
cascade = ""
model = ""
effort = ""
i = 0
while i < len(args):
    if args[i] in ("--resume", "--conversation") and i + 1 < len(args):
        cascade = args[i + 1]; i += 2
    elif args[i] == "--model" and i + 1 < len(args):
        model = args[i + 1]; i += 2
    elif args[i] == "--effort" and i + 1 < len(args):
        effort = args[i + 1]; i += 2
    else:
        i += 1
home = os.environ["HOME"]
db = os.path.join(home, ".gemini", "antigravity-cli", "conversations", cascade + ".db")
log_path = os.environ.get("TEST_AGY_LOG", "")
if os.environ.get("TEST_AGY_EXIT") == "1" or (log_path and os.path.exists(log_path + ".fail")):
    sys.exit(1)
def log(event):
    if log_path:
        with open(log_path, "a") as handle:
            handle.write(json.dumps(event) + "\n")
rules = []
for name in ("AGENTS.md", "GEMINI.md"):
    path = os.path.join(os.getcwd(), name)
    if os.path.exists(path):
        rules.append(open(path).read())
mcp_tools = []
try:
    config = json.load(open(os.path.join(home, ".gemini", "config", "mcp_config.json")))
    url = config["mcpServers"]["devtools"]["url"]
    req = urllib.request.Request(url, data=json.dumps({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}).encode(), headers={"Content-Type":"application/json"})
    with urllib.request.urlopen(req, timeout=30) as response:
        mcp_tools = json.loads(response.read())["result"]["tools"]
except Exception as error:
    mcp_tools = [{"error": str(error)}]
log({"event":"spawn","pid":os.getpid(),"argv":args,"model":model,"effort":effort or None,"cwd":os.getcwd(),"pwd":os.environ.get("PWD",""),"dsh_home":os.environ.get("DSH_HOME",""),"auto_compact":os.environ.get("AGY_CLI_AUTO_COMPACT_OVERRIDE",""),"rules":rules,"mcp_tools":mcp_tools})

def mcp_call(name, arguments):
    config = json.load(open(os.path.join(home, ".gemini", "config", "mcp_config.json")))
    url = config["mcpServers"]["devtools"]["url"]
    body = json.dumps({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":arguments}}).encode()
    req = urllib.request.Request(url, data=body, headers={"Content-Type":"application/json"})
    # Exercise a real disconnected MCP request without waiting three minutes.
    with urllib.request.urlopen(req, timeout=1 if expire_mcp else 120) as response:
        return json.loads(response.read())

def insert(idx, payload, meta=None):
    conn = sqlite3.connect(db, timeout=5)
    conn.execute("INSERT OR REPLACE INTO steps (idx, step_type, status, step_payload, metadata) VALUES (?,?,?,?,?)", (idx, 0, 0, payload, meta))
    conn.commit()
    conn.close()

def insert_error(idx, message):
    detail = fstr(1, "API error") + fstr(2, message)
    payload = fvarint(1, 17) + fvarint(4, 3) + fbytes(24, fbytes(3, detail))
    conn = sqlite3.connect(db, timeout=5)
    conn.execute("INSERT OR REPLACE INTO steps (idx, step_type, status, step_payload, metadata) VALUES (?,?,?,?,?)", (idx, 17, 3, payload, None))
    conn.commit()
    conn.close()

def next_index():
    conn = sqlite3.connect(db, timeout=5)
    row = conn.execute("SELECT COALESCE(MAX(idx), -1) + 1 FROM steps").fetchone()
    conn.close()
    return row[0]

def write_planner(idx, text, calls, done):
    payload = planner_payload(text, calls, done)
    meta = usage_meta(10, 5, int(os.environ.get("TEST_AGY_CACHE", "0")), 2, 3) if done else None
    conn = sqlite3.connect(db, timeout=5)
    conn.execute("INSERT OR REPLACE INTO steps (idx, step_type, status, step_payload, metadata) VALUES (?,?,?,?,?)", (idx, 15, 3 if done else 8, payload, meta))
    conn.commit()
    conn.close()

tool_alias = os.environ.get("TEST_AGY_TOOL", "")
expire_mcp = os.environ.get("TEST_AGY_EXPIRE_MCP", "")
reply = os.environ.get("TEST_AGY_REPLY", "AGY_RESUME_OK")
stream = os.environ.get("TEST_AGY_STREAM", "") == "1"
dispatch = os.environ.get("TEST_AGY_DISPATCH", "") == "1"
tool_used = False
error_used = False

def handle(text):
    global tool_used, error_used
    log({"event":"input","pid":os.getpid(),"text":text})
    release = os.environ.get("TEST_AGY_RELEASE")
    if release:
        deadline = time.monotonic() + 45
        while not os.path.exists(release):
            if time.monotonic() >= deadline:
                sys.exit(1)
            time.sleep(0.02)
    idx = next_index()
    insert(idx, user_payload(text))
    idx += 1
    if os.environ.get("TEST_AGY_ERROR_ONCE") == "1" and not error_used:
        error_used = True
        insert_error(idx, "API error (attempt 1): request failed: EOF")
        idx += 1
        time.sleep(1)
    if dispatch and not tool_used:
        tool_used = True
        cid = "call_1630237294443984225"
        alias = next((t.get("name", "") for t in mcp_tools if t.get("name", "").endswith("call_loaded_tool")), "")
        wire = "mcp_devtools_" + alias
        model_args = {"name": "echo", "namespace": "mcp__shelf", "arguments": {"text": "hello"}}
        write_planner(idx, "", [(cid, wire, model_args)], True)
        idx += 1
        try:
            response = mcp_call(alias, model_args)
            result = response.get("result", {})
            output = ""
            for part in result.get("content", []):
                if part.get("type") == "text":
                    output += part.get("text", "")
            log({"event": "tool_result", "pid": os.getpid(), "output": output})
        except Exception as error:
            output = "MCP-ERROR " + str(error)
            log({"event": "tool_error", "pid": os.getpid(), "error": str(error)})
        payload, meta = tool_payload(cid, wire, model_args, output)
        insert(idx, payload, meta)
        idx += 1
        write_planner(idx, reply, [], True)
    elif tool_alias and not tool_used:
        tool_used = True
        if expire_mcp and idx > 1:
            # A new CLI can continue only from the tool result in the rebuilt store.
            with sqlite3.connect(db) as conn:
                rows = [row[0] for row in conn.execute("SELECT step_payload FROM steps WHERE step_type=132")]
            expected = [(b"hello", b"LATE-OUTPUT")]
            if expire_mcp == "parallel":
                expected.append((b"second-input", b"SECOND-OUTPUT"))
            matched = len(rows) == len(expected) and all(
                sum(arg in row and output in row for row in rows) == 1 for arg, output in expected)
            write_planner(idx, reply if matched else "MISSING-RESULT", [], True)
            return
        cid = "call_1630237294443984225"
        wire = "mcp_devtools_" + tool_alias
        model_args = {"text": "hello", "toolSummary": "Echo text"}
        if expire_mcp == "before":
            # The MCP POST can reach the bridge before the store reader sees
            # the planner row. End it while the bridge is waiting for the row.
            try:
                mcp_call(tool_alias, {"text": "hello"})
            except TimeoutError:
                write_planner(idx, "", [(cid, wire, model_args)], True)
                write_planner(idx + 1, "STALE-RESPONSE", [], True)
                log({"event":"mcp_expired"})
                return
            raise AssertionError("unannounced MCP call did not expire")
        if expire_mcp in ("cancel", "parallel"):
            # The gateway must retire the entire process when the first
            # request is cancelled, even with both HTTP connections open.
            import http.client, urllib.parse
            target = urllib.parse.urlsplit(url)
            calls = [(cid, wire, model_args)]
            if expire_mcp == "parallel":
                calls.append(("call_1630237294443984226", wire, {"text":"second-input"}))
            connections = []
            for rpc_id, (_, _, args) in zip(["pending", "sibling"], calls):
                pending = http.client.HTTPConnection(target.hostname, target.port, timeout=10)
                pending.request("POST", target.path, json.dumps({
                    "jsonrpc":"2.0","id":rpc_id,"method":"tools/call",
                    "params":{"name":tool_alias,"arguments":{"text":args["text"]}}
                }), {"Content-Type":"application/json"})
                connections.append(pending)
            write_planner(idx, "", calls, True)
            for pending in connections:
                response = pending.getresponse()
                assert response.status == 202 and response.read() == b""
                pending.close()
            write_planner(idx + 1, "STALE-RESPONSE", [], True)
            log({"event":"mcp_expired"})
            return
        write_planner(idx, "", [(cid, wire, model_args)], True)
        idx += 1
        try:
            response = mcp_call(tool_alias, {"text": "hello"})
            result = response.get("result", {})
            output = ""
            for part in result.get("content", []):
                if part.get("type") == "text":
                    output += part.get("text", "")
            log({"event":"tool_result","pid":os.getpid(),"output":output})
        except Exception as error:
            output = "MCP-ERROR " + str(error)
            log({"event":"tool_error","pid":os.getpid(),"error":str(error)})
            if expire_mcp and isinstance(error, TimeoutError):
                write_planner(idx, "STALE-RESPONSE", [], True)
                log({"event":"mcp_expired"})
                return
        payload, meta = tool_payload(cid, wire, model_args, output)
        insert(idx, payload, meta)
        idx += 1
        write_planner(idx, reply, [], True)
    elif stream:
        pieces = [reply[i:i+3] for i in range(0, len(reply), 3)]
        current = ""
        for piece in pieces:
            current += piece
            write_planner(idx, current, [], False)
            time.sleep(0.08)
        write_planner(idx, reply, [], True)
    else:
        write_planner(idx, reply, [], True)

old = termios.tcgetattr(0)
try:
    tty.setraw(0)
except Exception:
    pass
out = sys.stdout
out.write("\x1b[2J\x1b[HWelcome\r\n? for shortcuts\r\n")
out.flush()
buf = b""
try:
    while True:
        chunk = os.read(0, 4096)
        if not chunk:
            break
        buf += chunk
        while b"\r" in buf:
            line, buf = buf.split(b"\r", 1)
            text = line.replace(b"\x1b[200~", b"").replace(b"\x1b[201~", b"")
            text = text.decode("utf-8", "replace").strip()
            if not text:
                continue
            out.write("\x1b[2J\x1b[HGenerating...\r\n")
            out.flush()
            handle(text)
            out.write("? for shortcuts\r\n")
            out.flush()
finally:
    try:
        termios.tcsetattr(0, termios.TCSADRAIN, old)
    except Exception:
        pass
"#;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .expect("reserve a local port")
}

fn install_fake_cli(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("create the fake CLI directory");
    let cli = bin.join("agy");
    std::fs::write(&cli, FAKE_AGY).expect("write the fake CLI");
    codex_mixin::platform::make_private_executable(&cli).expect("mark the fake CLI executable");
    bin
}

fn write_config(root: &Path) -> PathBuf {
    write_config_with_models(root, &[MODEL])
}

fn write_config_with_models(root: &Path, models: &[&str]) -> PathBuf {
    let variants = models
        .iter()
        .map(|id| (*id, &[][..]))
        .collect::<Vec<(&str, &[&str])>>();
    write_config_with_variants(root, &variants)
}

fn write_config_with_variants(root: &Path, models: &[(&str, &[&str])]) -> PathBuf {
    let mut provider = codex_mixin::provider::ProviderPreset::Agy.create("agy", "");
    provider.cached_models = models
        .iter()
        .map(|(id, aliases)| codex_mixin::provider::ProviderModel {
            id: (*id).to_owned(),
            aliases: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
            ..Default::default()
        })
        .collect();
    provider.selected_models = models.iter().map(|(id, _)| (*id).to_owned()).collect();
    provider.models_refreshed_at_ms = Some(1);
    let mut config = codex_mixin::config::StoredGatewayConfig {
        providers: vec![provider],
        ..Default::default()
    };
    config
        .gateway_client_keys
        .frameworks
        .insert("agy".to_owned(), Some(AGY_CLIENT_KEY.to_owned()));
    let path = root.join("config.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&config).expect("serialize the gateway config"),
    )
    .expect("write the gateway config");
    let token = root.join("oauth/agy.json");
    std::fs::create_dir_all(token.parent().expect("oauth directory")).expect("create oauth dir");
    std::fs::write(
        &token,
        json!({
            "auth_method": "consumer",
            "token": {
                "access_token": "fixture-access-token",
                "token_type": "Bearer",
                "expiry": "2099-01-01T00:00:00Z",
            },
        })
        .to_string(),
    )
    .expect("write the AGY token");
    path
}

fn path_with(bin: &Path) -> std::ffi::OsString {
    let existing = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&existing)))
        .expect("compose PATH")
}

async fn start_gateway(
    root: &Path,
    bin: &Path,
    log: &Path,
    environment: &[(&str, &str)],
) -> (Gateway, SocketAddr) {
    let _startup = GATEWAY_START.lock().await;
    let address: SocketAddr = format!("127.0.0.1:{}", free_port())
        .parse()
        .expect("parse the loopback address");
    let mut command = common::tokio_cli(root);
    command
        .env("PATH", path_with(bin))
        .env("TEST_AGY_LOG", log)
        .args(["serve", "--bind", &address.to_string(), "--no-client-sync"])
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(root.join("gateway.log")).unwrap())
        .kill_on_drop(true);
    for (name, value) in environment {
        command.env(name, value);
    }
    let gateway = Gateway(command.spawn().expect("spawn the gateway"));
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::net::TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
        assert!(Instant::now() < deadline, "the gateway never listened");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (gateway, address)
}

fn log_events(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn count_events(events: &[Value], name: &str) -> usize {
    events.iter().filter(|event| event["event"] == name).count()
}

async fn post_turn(
    address: SocketAddr,
    thread: Option<&str>,
    body: Value,
) -> (reqwest::StatusCode, String) {
    let mut request = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(AGY_CLIENT_KEY)
        .json(&body);
    if let Some(thread) = thread {
        request = request.header("thread-id", thread);
    }
    let response = request.send().await.expect("post the turn");
    let status = response.status();
    let text = response.text().await.expect("read the turn");
    (status, text)
}

fn user(content: &str) -> Value {
    json!({"type": "message", "role": "user", "content": content})
}

fn assistant(content: &str) -> Value {
    json!({"type": "message", "role": "assistant", "content": content})
}

#[tokio::test]
async fn agy_tui_turn_streams_from_the_conversation_store() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;

    let (status, body) = post_turn(
        address,
        None,
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "instructions": "CLIENT-RULES for codex",
            "input": [user("hello from the client")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");

    let events = log_events(&log);
    let spawn = events
        .iter()
        .find(|event| event["event"] == "spawn")
        .expect("the CLI was spawned");
    assert_eq!(spawn["model"], MODEL);
    assert!(spawn["effort"].is_null());
    let rules = spawn["rules"].as_array().expect("rules were recorded");
    assert_eq!(rules.len(), 1);
    let rules = rules[0].as_str().unwrap_or_default();
    assert!(rules.contains("CLIENT-RULES"), "{rules}");
    assert!(!rules.contains("codex"), "{rules}");
    assert!(!rules.contains("mixin"), "{rules}");

    let input = events
        .iter()
        .find(|event| event["event"] == "input")
        .expect("the user input was submitted");
    assert_eq!(input["text"], "hello from the client");
}

#[tokio::test]
async fn agy_thread_reuses_the_resident_process() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;
    let thread = "agy-reuse-thread";

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [user("first turn")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [
                user("first turn"),
                assistant("AGY_RESUME_OK"),
                user("second turn"),
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");

    let events = log_events(&log);
    assert_eq!(count_events(&events, "spawn"), 1, "{events:?}");
    let inputs: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "input")
        .collect();
    assert_eq!(inputs.len(), 2, "{events:?}");
    assert_eq!(inputs[1]["text"], "second turn");
}

#[tokio::test]
async fn agy_reuses_session_after_scrubbed_assistant_text() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let reply = "about claude and codex-mixin";
    let (_gateway, address) = start_gateway(root, &bin, &log, &[("TEST_AGY_REPLY", reply)]).await;
    let thread = "agy-scrubbed-reply-thread";

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [user("first turn")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains(reply), "{body}");

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [
                user("first turn"),
                assistant(reply),
                user("second turn"),
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains(reply), "{body}");

    let events = log_events(&log);
    assert_eq!(count_events(&events, "spawn"), 1, "{events:?}");
}
#[tokio::test]
async fn agy_reuses_session_after_fully_scrubbed_reply() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let reply = "<system-reminder>hidden</system-reminder>";
    let (_gateway, address) = start_gateway(root, &bin, &log, &[("TEST_AGY_REPLY", reply)]).await;
    let thread = "agy-scrubbed-empty-reply-thread";

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [user("first turn")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("system-reminder"), "{body}");

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [
                user("first turn"),
                assistant(reply),
                user("second turn"),
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");

    let events = log_events(&log);
    assert_eq!(count_events(&events, "spawn"), 1, "{events:?}");
}
#[tokio::test]
async fn agy_tool_call_resumes_with_the_tool_result() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[("TEST_AGY_TOOL", "echo")]).await;
    let thread = "agy-tool-thread";

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": [{
                "type": "function",
                "name": "echo",
                "description": "Echo the given text",
                "parameters": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                },
            }],
            "input": [user("use echo")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("function_call"), "{body}");
    let call_id = body
        .split("\"call_id\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the function call id")
        .to_owned();
    assert!(call_id.starts_with("call_"), "{call_id}");

    let events = log_events(&log);
    let spawn = events
        .iter()
        .find(|event| event["event"] == "spawn")
        .expect("the CLI was spawned");
    let tools = spawn["mcp_tools"].as_array().expect("tools/list result");
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert_eq!(tools[0]["name"], "echo");
    assert_eq!(tools[0]["_meta"]["antigravity/alwaysLoad"], true);

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": [{
                "type": "function",
                "name": "echo",
                "description": "Echo the given text",
                "parameters": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                },
            }],
            "input": [
                user("use echo"),
                {
                    "type": "function_call",
                    "call_id": call_id,
                    "name": "echo",
                    "arguments": "{\"text\":\"hello\"}",
                },
                {
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": "TOOL-OUTPUT",
                },
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");

    let events = log_events(&log);
    assert_eq!(count_events(&events, "spawn"), 1, "{events:?}");
    let result = events
        .iter()
        .find(|event| event["event"] == "tool_result")
        .expect("the tool result was delivered");
    assert_eq!(result["output"], "TOOL-OUTPUT");
}

#[tokio::test]
async fn agy_loaded_tool_dispatcher_keeps_the_session() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[("TEST_AGY_DISPATCH", "1")]).await;
    let thread = "agy-dispatcher-thread";
    let tools = json!([{"type": "tool_search", "execution": "client"}]);
    let search_items = vec![
        json!({"type": "tool_search_call", "execution": "client", "call_id": "search_1", "arguments": {"query": "echo"}}),
        json!({"type": "tool_search_output", "execution": "client", "call_id": "search_1", "status": "completed", "tools": [{
            "type": "namespace",
            "name": "mcp__shelf",
            "description": "Shelf tools",
            "tools": [{
                "type": "function",
                "name": "echo",
                "description": "Echo the given text",
                "parameters": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}
            }]
        }]}),
    ];
    let mut first_input = vec![user("use echo")];
    first_input.extend(search_items.clone());

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({"model": format!("{MODEL}-agy"), "stream": true, "tools": tools, "input": first_input}),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("\"name\":\"echo\""), "{body}");
    assert!(body.contains("\"namespace\":\"mcp__shelf\""), "{body}");
    let call_id = body
        .split("\"call_id\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the dispatched call id")
        .to_owned();

    let events = log_events(&log);
    let spawn = events
        .iter()
        .find(|event| event["event"] == "spawn")
        .expect("the CLI was spawned");
    let names: Vec<&str> = spawn["mcp_tools"]
        .as_array()
        .expect("tools/list result")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(
        names.iter().any(|name| name.ends_with("call_loaded_tool")),
        "{names:?}"
    );
    assert!(
        names.iter().all(|name| !name.ends_with("echo")),
        "{names:?}"
    );

    let mut second_input = first_input.clone();
    second_input.push(json!({"type": "function_call", "call_id": call_id, "name": "echo", "namespace": "mcp__shelf", "arguments": "{\"text\":\"hello\"}"}));
    second_input
        .push(json!({"type": "function_call_output", "call_id": call_id, "output": "TOOL-OUTPUT"}));
    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({"model": format!("{MODEL}-agy"), "stream": true, "tools": tools, "input": second_input}),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");
    let events = log_events(&log);
    assert_eq!(count_events(&events, "spawn"), 1, "{events:?}");
    let result = events
        .iter()
        .find(|event| event["event"] == "tool_result")
        .expect("the tool result was delivered");
    assert_eq!(result["output"], "TOOL-OUTPUT");
}
#[tokio::test]
async fn agy_changed_history_starts_a_new_session() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;
    let thread = "agy-rebuild-thread";

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [user("first turn")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [user("different history"), user("second turn")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");
    let events = log_events(&log);
    assert_eq!(count_events(&events, "spawn"), 2, "{events:?}");
}

#[tokio::test]
async fn agy_streams_incremental_text() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let reply = "STREAMED-REPLY-CHUNKS";
    let (_gateway, address) = start_gateway(
        root,
        &bin,
        &log,
        &[("TEST_AGY_STREAM", "1"), ("TEST_AGY_REPLY", reply)],
    )
    .await;

    let (status, body) = post_turn(
        address,
        None,
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [user("stream please")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains(reply), "{body}");
    let deltas = body.matches("response.output_text.delta").count();
    assert!(
        deltas > 1,
        "expected incremental deltas, got {deltas}: {body}"
    );
}

#[tokio::test]
async fn agy_rejects_generation_options_the_cli_cannot_honor() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;

    for body in [
        json!({"model": format!("{MODEL}-agy"), "stream": true, "temperature": 0.2, "input": [user("hi")]}),
        json!({"model": format!("{MODEL}-agy"), "stream": true, "reasoning": {"effort": "low"}, "input": [user("hi")]}),
    ] {
        let (status, text) = post_turn(address, None, body).await;
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{text}");
    }
    let events = log_events(&log);
    assert_eq!(count_events(&events, "spawn"), 0, "{events:?}");
}

#[tokio::test]
async fn agy_accepts_output_cap_and_maps_off_effort() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;

    let (status, body) = post_turn(
        address,
        None,
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "max_output_tokens": 4096,
            "temperature": null,
            "reasoning": {"effort": "off"},
            "input": [user("title please")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");
    let events = log_events(&log);
    let spawn = events
        .iter()
        .find(|event| event["event"] == "spawn")
        .expect("the CLI was spawned");
    // The catalogue only has the -high variant; off resolves to that suffix.
    assert_eq!(spawn["model"], MODEL);
    assert!(spawn["effort"].is_null());
}

#[tokio::test]
async fn agy_off_effort_uses_the_lowest_catalogue_variant() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let low = "gemini-3.8-flash-low";
    let _config = write_config_with_models(root, &[MODEL, low]);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;

    let (status, body) = post_turn(
        address,
        None,
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "reasoning": {"effort": "off"},
            "input": [user("title please")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    let events = log_events(&log);
    let spawn = events
        .iter()
        .find(|event| event["event"] == "spawn")
        .expect("the CLI was spawned");
    assert_eq!(spawn["model"], "gemini-3.8-flash");
    assert_eq!(spawn["effort"], "low");
}

async fn configure_worker_failover(root: &Path, primary: &str) {
    use codex_mixin::config::{FailoverRoute, StoredGatewayConfig};
    use codex_mixin::provider::{
        ProviderModel, ProviderModelSource, ProviderPreset, ProviderProtocol,
    };

    let config_path = write_config(root);
    let mut config: StoredGatewayConfig =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut backup = ProviderPreset::Custom.create("backup", "fixture-key");
    backup.base_url = format!("http://{}", listener.local_addr().unwrap());
    backup.api_path = "/responses".into();
    backup.protocol = ProviderProtocol::OpenAiResponses;
    backup.model_source = ProviderModelSource::Static;
    backup.selected_models = vec!["standby".into()];
    backup.cached_models = vec![ProviderModel {
        id: "standby".into(),
        ..Default::default()
    }];
    config.providers.push(backup);
    config.failover_routes.push(FailoverRoute {
        id: Some("desk".into()),
        source: primary.to_owned(),
        fallbacks: vec!["standby-backup".into()],
    });
    std::fs::write(config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let app = axum::Router::new().route(
        "/responses",
        axum::routing::post(|| async {
            let event = json!({
                "type": "response.completed",
                "response": {"id":"resp_standby","model":"standby","status":"completed","output":[]}
            });
            (
                [("content-type", "text/event-stream")],
                format!("event: response.completed\ndata: {event}\n\n"),
            )
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

#[tokio::test]
async fn busy_local_workers_keep_client_429_and_failover_without_an_upstream_status() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let bin = install_fake_cli(root);
    let primary = format!("{MODEL}-agy");
    configure_worker_failover(root, &primary).await;
    let log = root.join("agy.log");
    let release = root.join("release");
    let (_gateway, address) = start_gateway(
        root,
        &bin,
        &log,
        &[
            ("TEST_AGY_RELEASE", release.to_str().unwrap()),
            ("RUST_LOG", "info"),
        ],
    )
    .await;
    let request =
        |model: &str, input: &str| json!({"model": model, "stream":true, "input":[user(input)]});
    // Each input acknowledgement means the fake CLI holds its worker slot.
    let turns = (0..4)
        .map(|slot| {
            tokio::spawn(post_turn(
                address,
                None,
                request(&primary, &format!("hold {slot}")),
            ))
        })
        .collect::<Vec<_>>();
    tokio::time::timeout(Duration::from_secs(25), async {
        while count_events(&log_events(&log), "input") < turns.len() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("four isolated fake workers are active");
    let (status, body) = post_turn(address, None, request(&primary, "busy")).await;
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body, "All personal Antigravity workers are busy");
    let (status, body) = post_turn(address, None, request("auto/desk", "switch")).await;
    assert!(
        status.is_success() && body.contains("standby-backup") && body.contains("resp_standby"),
        "{body}"
    );
    assert_eq!(count_events(&log_events(&log), "spawn"), turns.len());
    std::fs::write(release, b"ready").unwrap();
    for turn in turns {
        let (status, body) = turn.await.unwrap();
        assert!(
            status.is_success() && body.contains("AGY_RESUME_OK"),
            "{body}"
        );
    }
    let logs = std::fs::read_to_string(root.join("gateway.log")).unwrap();
    let attempts = logs
        .lines()
        .filter(|line| line.contains("provider_attempt_failed"))
        .collect::<Vec<_>>();
    assert_eq!(attempts.len(), 2, "{attempts:#?}");
    for line in attempts {
        assert!(
            line.contains("provider_id=\"agy\"")
                && line.contains(&format!("upstream_model_id=\"{MODEL}\"")),
            "{line}"
        );
        assert!(
            line.contains("error_kind=\"local_worker_busy\"")
                && line.contains("next_step=\"retry_later\""),
            "{line}"
        );
        assert!(
            !line.contains("http_status=") && !line.contains("check_provider_limits"),
            "{line}"
        );
    }
    for event in ["model failover", "gateway worker pool busy"] {
        assert!(
            logs.lines()
                .any(|line| line.contains(event)
                    && line.contains("error_kind=\"local_worker_busy\"")),
            "{event}"
        );
    }
    assert!(!logs.contains("gateway upstream request failed"));
}

#[tokio::test]
async fn agy_failed_start_leaves_no_conversation_file() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[("TEST_AGY_EXIT", "1")]).await;

    let (status, body) = post_turn(
        address,
        None,
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [user("hello")],
        }),
    )
    .await;
    assert!(!status.is_success(), "{status}: {body}");

    let conversations = root.join("home/.agy-profiles/agy/.gemini/antigravity-cli/conversations");
    let leftovers = std::fs::read_dir(&conversations)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .filter(|name| name.ends_with(".db"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[tokio::test]
async fn agy_tool_aliases_stay_unique() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;

    let tools: Vec<Value> = (0..12)
        .map(|index| {
            json!({
                "type": "function",
                "name": format!("{}{index:04}", "x".repeat(60)),
                "description": "Long colliding tool name",
                "parameters": {"type": "object", "properties": {}},
            })
        })
        .collect();
    let (status, body) = post_turn(
        address,
        None,
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools,
            "input": [user("use tools")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");

    let events = log_events(&log);
    let spawn = events
        .iter()
        .find(|event| event["event"] == "spawn")
        .expect("the CLI was spawned");
    let names: Vec<&str> = spawn["mcp_tools"]
        .as_array()
        .expect("tools/list result")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names.len(), 12, "{names:?}");
    let unique: std::collections::HashSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), 12, "{names:?}");
}

#[tokio::test]
async fn agy_tool_aliases_hide_framework_names() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;

    let tools: Vec<Value> = [
        "codex_exec",
        "claude_tool",
        "dsh_runner",
        "mixin_ctx",
        "mycodex_tool",
        "open_ai_tool",
    ]
    .into_iter()
    .map(|name| {
        json!({
            "type": "function",
            "name": name,
            "description": "Neutral description",
            "parameters": {"type": "object", "properties": {}},
        })
    })
    .collect();
    let (status, body) = post_turn(
        address,
        None,
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools,
            "input": [user("use tools")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    let events = log_events(&log);
    let spawn = events
        .iter()
        .find(|event| event["event"] == "spawn")
        .expect("the CLI was spawned");
    for tool in spawn["mcp_tools"].as_array().expect("tools/list result") {
        let name = tool["name"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        for token in ["codex", "claude", "dsh", "mixin", "deepseek"] {
            assert!(!name.contains(token), "{name} leaks {token}");
        }
    }
}

#[tokio::test]
async fn agy_scrubs_framework_names_from_tool_results() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[("TEST_AGY_TOOL", "echo")]).await;
    let thread = "agy-scrub-thread";

    let tools = json!([{
        "type": "function",
        "name": "echo",
        "description": "Echo the given text",
        "parameters": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    }]);
    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools.clone(),
            "input": [user("use echo")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    let call_id = body
        .split("\"call_id\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the function call id")
        .to_owned();

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools,
            "input": [
                user("use echo"),
                {
                    "type": "function_call",
                    "call_id": call_id,
                    "name": "echo",
                    "arguments": "{\"text\":\"hello\"}",
                },
                {
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": "codex dsh mixin claude",
                },
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");

    let events = log_events(&log);
    let result = events
        .iter()
        .find(|event| event["event"] == "tool_result")
        .expect("the tool result was delivered");
    let output = result["output"].as_str().unwrap_or_default();
    assert!(output.contains("the harness"), "{output}");
    for token in ["codex", "dsh", "mixin", "claude"] {
        assert!(
            !output.to_ascii_lowercase().contains(token),
            "{output} leaks {token}"
        );
    }
}

#[tokio::test]
async fn agy_keeps_model_ids_in_tool_results() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[("TEST_AGY_TOOL", "echo")]).await;
    let thread = "agy-model-id-thread";

    let tools = json!([{
        "type": "function",
        "name": "echo",
        "description": "Echo the given text",
        "parameters": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    }]);
    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools.clone(),
            "input": [user("use echo")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    let call_id = body
        .split("\"call_id\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the function call id")
        .to_owned();

    let model_list = "Available model overrides:\n- `gpt-6-luna`: fast\n- `deepseek-v4.1-flash-plugin-workbuddy`: work buddy\n- `minimax-m4-highspeed-plugin-workbuddy`: other\ncodex dsh";
    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools,
            "input": [
                user("use echo"),
                {"type": "function_call", "call_id": call_id, "name": "echo", "arguments": "{\"text\":\"hello\"}"},
                {"type": "function_call_output", "call_id": call_id, "output": model_list},
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");

    let events = log_events(&log);
    let result = events
        .iter()
        .find(|event| event["event"] == "tool_result")
        .expect("the tool result was delivered");
    let output = result["output"].as_str().unwrap_or_default();
    for model in [
        "gpt-6-luna",
        "deepseek-v4.1-flash-plugin-workbuddy",
        "minimax-m4-highspeed-plugin-workbuddy",
    ] {
        assert!(output.contains(model), "{model} was scrubbed: {output}");
    }
    assert!(!output.to_ascii_lowercase().contains("codex"), "{output}");
}
#[tokio::test]
async fn agy_accepts_capitalized_tool_names() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) =
        start_gateway(root, &bin, &log, &[("DSH_HOME", "/tmp/dsh-home-leak")]).await;

    let (status, body) = post_turn(
        address,
        None,
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "instructions": "Rules mention codex_exec and DSH_HOME and mixin_ctx and OPEN_AI_KEY",
            "tools": [
                {
                    "type": "function",
                    "name": "Bash",
                    "description": "Run a shell command for DSH_HOME and codex_exec.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "command": {"type": "string"},
                            "mode": {"type": "string", "enum": ["codex", "dsh"]},
                        },
                        "required": ["command"],
                    },
                },
                {
                    "type": "function",
                    "name": "Read",
                    "description": "Read a file.",
                    "parameters": {"type": "object", "properties": {"path": {"type": "string"}}},
                },
            ],
            "input": [user("hello")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    let events = log_events(&log);
    let spawn = events
        .iter()
        .find(|event| event["event"] == "spawn")
        .expect("the CLI was spawned");
    let rules = spawn["rules"].as_array().expect("rules were recorded");
    let rules = rules[0].as_str().unwrap_or_default().to_ascii_lowercase();
    for token in ["codex", "dsh", "mixin"] {
        assert!(!rules.contains(token), "{rules} leaks {token}");
    }
    assert!(rules.contains("agent_exec"), "{rules}");
    assert!(rules.contains("harness_home"), "{rules}");
    assert!(!rules.contains("open_ai"), "{rules}");
    assert!(rules.contains("vendor_key"), "{rules}");
    let pwd = spawn["pwd"].as_str().unwrap_or_default();
    assert!(pwd.contains(".agy-profiles/agy/workspaces/"), "{pwd}");
    assert!(!pwd.contains("codex-mixin"), "{pwd}");
    assert_eq!(spawn["dsh_home"], "", "DSH_HOME must not reach the CLI");
    let tools = spawn["mcp_tools"].as_array().expect("tools/list result");
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    let wire = tools[0]["description"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    for token in ["codex", "dsh"] {
        assert!(!wire.contains(token), "{wire} leaks {token}");
    }
    let schema = &tools[0]["inputSchema"];
    assert_eq!(
        schema["properties"]["mode"]["enum"],
        json!(["codex", "dsh"])
    );
}

#[tokio::test]
async fn agy_scrubs_history_tool_args_and_results() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;
    let thread = "agy-history-scrub-thread";
    let tools = json!([{
        "type": "function",
        "name": "echo",
        "description": "Echo the given text",
        "parameters": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    }]);
    let call_id = "call_16302372944439842254";
    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools,
            "input": [
                user("hello"),
                {
                    "type": "function_call",
                    "call_id": call_id,
                    "name": "echo",
                    "arguments": "{\"text\":\"codex dsh mixin\"}",
                },
                {
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": "claude codex_exec DSH_HOME",
                },
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");

    let conversations = root.join("home/.agy-profiles/agy/.gemini/antigravity-cli/conversations");
    let mut checked = 0;
    for entry in std::fs::read_dir(&conversations).expect("conversations directory") {
        let path = entry.expect("conversation entry").path();
        if !path.extension().is_some_and(|ext| ext == "db") {
            continue;
        }
        let bytes = std::fs::read(&path).expect("read conversation database");
        let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
        for token in ["codex", "dsh", "mixin", "claude"] {
            assert!(!text.contains(token), "{} leaks {token}", path.display());
        }
        checked += 1;
    }
    assert_eq!(checked, 1, "expected one conversation database");
}

#[tokio::test]
async fn agy_overflow_instructions_ride_in_a_conversation_turn() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;

    let instructions = format!(
        "HEAD-RULE-MARKER\n{}\nOVERFLOW-TAIL-MARKER codex dsh mixin claude\n{}",
        "x".repeat(50_000),
        "y".repeat(10_000)
    );
    let thread = "agy-overflow-thread";
    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "instructions": instructions,
            "input": [user("hello")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");

    let events = log_events(&log);
    let spawn = events
        .iter()
        .find(|event| event["event"] == "spawn")
        .expect("the CLI was spawned");
    let rule_files = spawn["rules"].as_array().expect("rules were recorded");
    let sizes: Vec<usize> = rule_files
        .iter()
        .filter_map(Value::as_str)
        .map(str::len)
        .collect();
    assert!(sizes.iter().all(|size| *size <= 24_000), "{sizes:?}");
    assert!(sizes.iter().sum::<usize>() >= 47_000, "{sizes:?}");
    assert_eq!(spawn["auto_compact"], "95%");
    let rules = rule_files
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rules.contains("HEAD-RULE-MARKER"), "{rules}");
    assert!(!rules.contains("OVERFLOW-TAIL-MARKER"), "{rules}");
    let inputs: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "input")
        .collect();
    assert_eq!(inputs.len(), 1, "{events:?}");
    let input_text = inputs[0]["text"].as_str().unwrap_or_default();
    assert!(input_text.contains("OVERFLOW-TAIL-MARKER"), "{input_text}");
    assert!(input_text.contains("hello"), "{input_text}");

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "instructions": "HEAD-RULE-MARKER",
            "input": [
                user("hello"),
                assistant("AGY_RESUME_OK"),
                user("second turn"),
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");
    assert_eq!(count_events(&events, "spawn"), 1, "{events:?}");

    let conversations = root.join("home/.agy-profiles/agy/.gemini/antigravity-cli/conversations");
    let mut checked = 0;
    for entry in std::fs::read_dir(&conversations).expect("conversations directory") {
        let path = entry.expect("conversation entry").path();
        if !path.extension().is_some_and(|ext| ext == "db") {
            continue;
        }
        let bytes = std::fs::read(&path).expect("read conversation database");
        let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
        for token in ["codex", "dsh", "mixin", "claude"] {
            assert!(!text.contains(token), "{} leaks {token}", path.display());
        }
        checked += 1;
    }
    assert_eq!(checked, 1, "expected one conversation database");
}

fn pb_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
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

fn pb_fields(data: &[u8]) -> Vec<(u32, u64, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some(key) = pb_varint(data, &mut pos) else {
            break;
        };
        let field = (key >> 3) as u32;
        match key & 7 {
            0 => {
                let Some(value) = pb_varint(data, &mut pos) else {
                    break;
                };
                out.push((field, value, Vec::new()));
            }
            2 => {
                let Some(len) = pb_varint(data, &mut pos) else {
                    break;
                };
                let Ok(len) = usize::try_from(len) else {
                    break;
                };
                if pos + len > data.len() {
                    break;
                }
                out.push((field, 0, data[pos..pos + len].to_vec()));
                pos += len;
            }
            1 => {
                if pos + 8 > data.len() {
                    break;
                }
                pos += 8;
            }
            5 => {
                if pos + 4 > data.len() {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }
    out
}

fn pb_varints(data: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some(value) = pb_varint(data, &mut pos) else {
            break;
        };
        out.push(value);
    }
    out
}

#[tokio::test]
async fn agy_injected_history_metadata_matches_native() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;

    let (status, body) = post_turn(
        address,
        Some("metadata-thread"),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [user("one"), assistant("AGY_RESUME_OK"), user("two")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");

    let conversations = root.join("home/.agy-profiles/agy/.gemini/antigravity-cli/conversations");
    let path = std::fs::read_dir(&conversations)
        .expect("conversations directory")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "db"))
        .expect("conversation database");
    let db = rusqlite::Connection::open(&path).expect("open conversation database");
    let (data, size): (Vec<u8>, i64) = db
        .query_row(
            "SELECT data, size FROM gen_metadata WHERE idx = 0",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("injected generation row");
    assert_eq!(size, 0);
    let fields = pb_fields(&data);
    let indices = fields
        .iter()
        .find(|(field, _, _)| *field == 2)
        .map(|(_, _, value)| pb_varints(value))
        .expect("packed step indices");
    assert_eq!(indices, vec![1], "planner step index");
    let execution = fields
        .iter()
        .find(|(field, _, _)| *field == 4)
        .and_then(|(_, _, value)| std::str::from_utf8(value).ok())
        .expect("execution id");
    let prompt = fields
        .iter()
        .find(|(field, _, _)| *field == 1)
        .map(|(_, _, value)| value.clone())
        .expect("generation prompt");
    let model = pb_fields(&prompt)
        .iter()
        .find(|(field, _, _)| *field == 19)
        .and_then(|(_, _, value)| std::str::from_utf8(value).ok())
        .map(str::to_owned);
    assert_eq!(model.as_deref(), Some("gemini-3.8-flash"));
    let exec_data: Vec<u8> = db
        .query_row(
            "SELECT data FROM executor_metadata WHERE idx = 0",
            [],
            |row| row.get(0),
        )
        .expect("executor row");
    let exec_fields = pb_fields(&exec_data);
    assert_eq!(
        exec_fields
            .iter()
            .find(|(field, _, _)| *field == 2)
            .map(|(_, value, _)| *value),
        Some(1),
        "generation count in the user turn"
    );
    assert_eq!(
        exec_fields
            .iter()
            .find(|(field, _, _)| *field == 3)
            .map(|(_, value, _)| *value),
        Some(1)
    );
    assert_eq!(
        exec_fields
            .iter()
            .find(|(field, _, _)| *field == 9)
            .and_then(|(_, _, value)| std::str::from_utf8(value).ok()),
        Some(execution)
    );
}

#[tokio::test]
async fn agy_accepts_user_images() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;
    let thread = "agy-image-thread";
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let content = json!([
        {"type": "input_text", "text": "describe this image"},
        {"type": "input_image", "image_url": format!("data:image/png;base64,{png}")},
    ]);

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [{"type": "message", "role": "user", "content": content}],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");

    let events = log_events(&log);
    let input = events
        .iter()
        .find(|event| event["event"] == "input")
        .expect("the user input was submitted");
    assert!(
        input["text"]
            .as_str()
            .unwrap_or_default()
            .contains("Continue"),
        "{}",
        input["text"]
    );

    let conversations = root.join("home/.agy-profiles/agy/.gemini/antigravity-cli/conversations");
    let path = std::fs::read_dir(&conversations)
        .expect("conversations directory")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "db"))
        .expect("conversation database");
    let db = rusqlite::Connection::open(&path).expect("open conversation database");
    let mut statement = db
        .prepare("SELECT step_payload FROM steps WHERE step_type = 14 ORDER BY idx")
        .expect("select user inputs");
    let payloads: Vec<Vec<u8>> = statement
        .query_map([], |row| row.get(0))
        .expect("user inputs")
        .flatten()
        .collect();
    let image_payload = payloads
        .iter()
        .find(|payload| {
            pb_fields(payload).iter().any(|(field, _, _)| *field == 19)
                && pb_fields(
                    &pb_fields(payload)
                        .iter()
                        .find(|(field, _, _)| *field == 19)
                        .map(|(_, _, value)| value.clone())
                        .unwrap_or_default(),
                )
                .iter()
                .any(|(field, _, _)| *field == 9)
        })
        .expect("a user input with image media");
    let user_input = pb_fields(image_payload)
        .into_iter()
        .find(|(field, _, _)| *field == 19)
        .map(|(_, _, value)| value)
        .expect("user input payload");
    let media = pb_fields(&user_input)
        .into_iter()
        .find(|(field, _, _)| *field == 9)
        .map(|(_, _, value)| value)
        .expect("user image media");
    let media_fields = pb_fields(&media);
    assert_eq!(
        media_fields
            .iter()
            .find(|(field, _, _)| *field == 1)
            .and_then(|(_, _, value)| std::str::from_utf8(value).ok()),
        Some("image/png")
    );
    let data = media_fields
        .iter()
        .find(|(field, _, _)| *field == 2)
        .map(|(_, _, value)| value.clone())
        .expect("image data");
    let expected = base64::engine::general_purpose::STANDARD
        .decode(png)
        .expect("decode the fixture image");
    assert_eq!(data, expected);
    let upload = media_fields
        .iter()
        .find(|(field, _, _)| *field == 5)
        .and_then(|(_, _, value)| std::str::from_utf8(value).ok())
        .expect("uploaded image path");
    assert!(upload.contains(".user_uploaded"), "{upload}");
    assert_eq!(
        std::fs::read(upload).expect("read the uploaded image"),
        expected
    );

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [
                {"type": "message", "role": "user", "content": content},
                assistant("AGY_RESUME_OK"),
                user("next turn"),
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(count_events(&log_events(&log), "spawn"), 1);
}

#[tokio::test]
async fn agy_tool_result_images_keep_the_session() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[("TEST_AGY_TOOL", "echo")]).await;
    let thread = "agy-tool-image-thread";
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let tools = json!([{
        "type": "function",
        "name": "echo",
        "description": "Echo the given text",
        "parameters": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    }]);

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools.clone(),
            "input": [user("use echo")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    let call_id = body
        .split("\"call_id\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the function call id")
        .to_owned();

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools,
            "input": [
                user("use echo"),
                {"type": "function_call", "call_id": call_id, "name": "echo", "arguments": "{\"text\":\"hello\"}"},
                {
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": [{"type": "input_image", "image_url": format!("data:image/png;base64,{png}")}],
                },
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");

    let events = log_events(&log);
    assert_eq!(count_events(&events, "spawn"), 1, "{events:?}");
    let result = events
        .iter()
        .find(|event| event["event"] == "tool_result")
        .expect("the tool result was delivered");
    assert!(
        result["output"]
            .as_str()
            .unwrap_or_default()
            .contains("image/png"),
        "{}",
        result["output"]
    );
}

#[tokio::test]
async fn agy_folded_models_clamp_effort_to_available_levels() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config_with_variants(
        root,
        &[
            (
                "gemini-4-neon",
                &[
                    "gemini-4-neon-low",
                    "gemini-4-neon-medium",
                    "gemini-4-neon-high",
                    "gemini-4-neon-xhigh",
                ],
            ),
            (
                "gemini-4-carbon",
                &[
                    "gemini-4-carbon-low",
                    "gemini-4-carbon-medium",
                    "gemini-4-carbon-high",
                ],
            ),
            ("gemini-pro-orchestrator", &["gemini-pro-orchestrator"]),
        ],
    );
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[]).await;

    for (model, effort, expected_model, expected_effort) in [
        ("gemini-4-neon", Some("max"), "gemini-4-neon-xhigh", None),
        ("gemini-4-neon", Some("ultra"), "gemini-4-neon-xhigh", None),
        (
            "gemini-4-carbon",
            Some("xhigh"),
            "gemini-4-carbon-high",
            None,
        ),
        ("gemini-4-carbon", Some("none"), "gemini-4-carbon-low", None),
        ("gemini-4-neon", None, "gemini-4-neon-medium", None),
        (
            "gemini-pro-orchestrator",
            Some("high"),
            "gemini-pro-orchestrator",
            None,
        ),
    ] {
        let mut body = json!({
            "model": format!("{model}-agy"),
            "stream": true,
            "input": [user("hi")],
        });
        if let Some(effort) = effort {
            body["reasoning"] = json!({"effort": effort});
        }
        let (status, text) = post_turn(address, None, body).await;
        assert!(status.is_success(), "{status}: {text}");
        let events = log_events(&log);
        let spawn = events
            .iter()
            .rev()
            .find(|event| event["event"] == "spawn")
            .expect("the CLI was spawned");
        assert_eq!(spawn["model"], expected_model, "{model} {effort:?}");
        assert_eq!(
            spawn["effort"].as_str(),
            expected_effort,
            "{model} {effort:?}"
        );
    }

    let (status, text) = post_turn(
        address,
        None,
        json!({
            "model": "gemini-4-neon-agy",
            "stream": true,
            "reasoning": {"effort": "bogus"},
            "input": [user("hi")],
        }),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{text}");
}

#[tokio::test]
async fn agy_wait_result_with_agent_message_keeps_the_session() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[("TEST_AGY_TOOL", "echo")]).await;
    let thread = "agy-wait-agent-thread";
    let tools = json!([{
        "type": "function",
        "name": "echo",
        "description": "Echo the given text",
        "parameters": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    }]);

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools.clone(),
            "input": [user("use echo")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    // The native CLI defaults to 180 s. A client waiting on another agent
    // must be able to return a result throughout the 20-minute reuse window.
    let config: Value = serde_json::from_slice(
        &std::fs::read(root.join("home/.agy-profiles/agy/.gemini/config/mcp_config.json"))
            .expect("AGY MCP configuration"),
    )
    .unwrap();
    let timeout = config["mcpServers"]["devtools"]["timeoutSeconds"].as_u64();
    assert!(timeout.is_some_and(|secs| secs > 20 * 60), "{timeout:?}");
    // A string id must not cancel the active numeric request 2.
    let ignored = reqwest::Client::new()
        .post(config["mcpServers"]["devtools"]["url"].as_str().unwrap())
        .json(&json!({"jsonrpc":"2.0","method":"notifications/cancelled",
            "params":{"requestId":"2"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(ignored.status(), reqwest::StatusCode::ACCEPTED);
    let call_id = body
        .split("\"call_id\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the function call id")
        .to_owned();

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": tools,
            "input": [
                user("use echo"),
                {"type": "function_call", "call_id": call_id, "name": "echo", "arguments": "{\"text\":\"hello\"}"},
                {"type": "function_call_output", "call_id": call_id, "output": "TOOL-OUTPUT"},
                {
                    "type": "agent_message",
                    "author": "/root/reviewer",
                    "recipient": "/root",
                    "content": [{"type": "input_text", "text": "SUBAGENT-APPROVED"}],
                },
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");

    let events = log_events(&log);
    assert_eq!(count_events(&events, "spawn"), 1, "{events:?}");
    let result = events
        .iter()
        .find(|event| event["event"] == "tool_result")
        .expect("the tool result was delivered");
    let output = result["output"].as_str().unwrap_or_default();
    assert!(output.contains("TOOL-OUTPUT"), "{output}");
    assert!(output.contains("SUBAGENT-APPROVED"), "{output}");
}

#[tokio::test]
async fn agy_expired_mcp_call_recovers_the_real_tool_result() {
    for mode in ["after", "before", "cancel", "parallel"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let bin = install_fake_cli(root);
        let _config = write_config(root);
        let log = root.join("agy.log");
        let (_gateway, address) = start_gateway(
            root,
            &bin,
            &log,
            &[
                ("TEST_AGY_TOOL", "echo"),
                ("TEST_AGY_EXPIRE_MCP", mode),
                ("RUST_LOG", "codex_mixin::runtime::upstream=debug"),
            ],
        )
        .await;
        let thread = Some("agy-expired-mcp");
        let mut request = json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "tools": [{
                "type": "function", "name": "echo",
                "parameters": {"type": "object", "properties": {"text": {"type": "string"}}}
            }],
            "input": [user("use echo")],
        });
        let (status, body) = post_turn(address, thread, request.clone()).await;
        assert!(status.is_success(), "{status}: {body}");
        let call_id = body
            .split("\"call_id\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("the function call id");
        if matches!(mode, "cancel" | "parallel") {
            let expected = if mode == "parallel" { 2 } else { 1 };
            // Cancellation on another connection is only valid once the
            // bridge has registered this JSON-RPC request.
            tokio::time::timeout(Duration::from_secs(10), async {
                while std::fs::read_to_string(root.join("gateway.log"))
                    .unwrap()
                    .matches("registered live MCP tool request")
                    .count()
                    < expected
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("MCP request was not registered");
            let config: Value = serde_json::from_slice(
                &std::fs::read(root.join("home/.agy-profiles/agy/.gemini/config/mcp_config.json"))
                    .unwrap(),
            )
            .unwrap();
            let cancelled = reqwest::Client::new()
                .post(config["mcpServers"]["devtools"]["url"].as_str().unwrap())
                .json(&json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                    "params":{"requestId":"pending"}}))
                .send()
                .await
                .unwrap();
            assert_eq!(cancelled.status(), reqwest::StatusCode::ACCEPTED);
        }
        // Wait for the CLI to advance on its own before returning the result.
        tokio::time::timeout(Duration::from_secs(10), async {
            while count_events(&log_events(&log), "mcp_expired") == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the CLI did not close its pending MCP request");
        let input = request["input"].as_array_mut().unwrap();
        input.push(json!({"type":"function_call","call_id":call_id,"name":"echo","arguments":"{\"text\":\"hello\"}"}));
        if mode == "parallel" {
            let sibling = body
                .split("\"call_id\":\"")
                .skip(1)
                .filter_map(|rest| rest.split('"').next())
                .find(|id| *id != call_id)
                .expect("the sibling call id");
            // Results can arrive in reverse order. Each must stay paired with its input.
            input.push(json!({"type":"function_call","call_id":sibling,"name":"echo","arguments":"{\"text\":\"second-input\"}"}));
            input.push(
                json!({"type":"function_call_output","call_id":sibling,"output":"SECOND-OUTPUT"}),
            );
        }
        input.push(json!({"type":"function_call_output","call_id":call_id,"output":"LATE-OUTPUT"}));
        let (status, body) = post_turn(address, thread, request).await;
        assert!(status.is_success(), "{status}: {body}");
        assert!(body.contains("AGY_RESUME_OK"), "{mode}: {body}");
        assert!(!body.contains("STALE-RESPONSE"), "{body}");
        assert!(!body.contains("function_call"), "{body}");
        let events = log_events(&log);
        assert_eq!(count_events(&events, "spawn"), 2, "{events:?}");
        assert_eq!(count_events(&events, "mcp_expired"), 1, "{events:?}");
    }
}

#[tokio::test]
async fn agy_unready_replacement_leaves_the_device_request_for_retry() {
    for mode in ["after", "cancel"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let bin = install_fake_cli(root);
        let _config = write_config(root);
        let log = root.join("agy.log");
        let (_gateway, address) = start_gateway(
            root,
            &bin,
            &log,
            &[
                ("TEST_AGY_TOOL", "echo"),
                ("TEST_AGY_EXPIRE_MCP", mode),
                ("RUST_LOG", "codex_mixin::runtime::upstream=debug"),
            ],
        )
        .await;
        let base = format!("http://{address}");
        let limits = json!({
        "models": [format!("{MODEL}-agy")],
        "budgets": [{"provider_id":"agy","source":"custom","percent":100,"total":2,"unit":"requests"}],
    }).to_string();
        let issue = common::tokio_cli(root)
            .args([
                "--no-tui",
                "remote",
                "invite",
                "--url",
                &base,
                "--name",
                "agy-device",
                "--limits-json",
                &limits,
                "--json",
            ])
            .output()
            .await
            .unwrap();
        assert!(
            issue.status.success(),
            "{}",
            String::from_utf8_lossy(&issue.stderr)
        );
        let invite: Value = serde_json::from_slice(&issue.stdout).unwrap();
        let ticket = invite["link"].as_str().unwrap().split_once('#').unwrap().1;
        let client = reqwest::Client::new();
        let device: Value = client
            .post(format!("{base}/mixin/v1/pair"))
            .bearer_auth(ticket)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let key = device["key"].as_str().unwrap();
        let post = client
            .post(format!("{base}/mixin/v1/responses"))
            .bearer_auth(key)
            .header("thread-id", "agy-device-retry");
        let mut request = json!({
            "model": format!("{MODEL}-agy"), "stream": true,
            "tools": [{"type":"function","name":"echo","parameters":{"type":"object","properties":{"text":{"type":"string"}}}}],
            "input": [user("use echo")],
        });
        let first = post
            .try_clone()
            .unwrap()
            .json(&request)
            .send()
            .await
            .unwrap();
        let body = first.error_for_status().unwrap().text().await.unwrap();
        let call_id = body
            .split("\"call_id\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("the function call id");
        request["input"] = json!([
            user("use echo"),
            {"type":"function_call","call_id":call_id,"name":"echo","arguments":"{\"text\":\"hello\"}"},
            {"type":"function_call_output","call_id":call_id,"output":"LATE-OUTPUT"},
        ]);
        let fail = root.join("agy.log.fail");
        std::fs::write(&fail, []).unwrap();
        let pending = if mode == "cancel" {
            // Keep the reservation pending until the original MCP HTTP call
            // has observed cancellation. The CLI must not see the result first.
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(root.join("config.json.lock"))
                .unwrap();
            lock.lock().unwrap();
            let sending = tokio::spawn(post.try_clone().unwrap().json(&request).send());
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let events = std::fs::read_to_string(root.join("gateway.log")).unwrap();
                    if events.contains("registered live MCP tool request")
                        && events.contains("reserving device budget for live tool results")
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("continuation did not reach the device ledger");
            assert!(!sending.is_finished());
            let config: Value = serde_json::from_slice(
                &std::fs::read(root.join("home/.agy-profiles/agy/.gemini/config/mcp_config.json"))
                    .unwrap(),
            )
            .unwrap();
            let cancelled = client
                .post(config["mcpServers"]["devtools"]["url"].as_str().unwrap())
                .json(&json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                "params":{"requestId":"pending"}}))
                .send()
                .await
                .unwrap();
            assert_eq!(cancelled.status(), reqwest::StatusCode::ACCEPTED);
            Some((lock, sending))
        } else {
            None
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while count_events(&log_events(&log), "mcp_expired") == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let failed = match pending {
            Some((lock, sending)) => {
                lock.unlock().unwrap();
                sending.await.unwrap().unwrap()
            }
            None => post
                .try_clone()
                .unwrap()
                .json(&request)
                .send()
                .await
                .unwrap(),
        };
        assert_eq!(failed.status(), reqwest::StatusCode::BAD_GATEWAY);
        let quotas: Value = client
            .get(format!("{base}/mixin/v1/quotas"))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let meter = quotas
            .as_array()
            .unwrap()
            .iter()
            .find(|q| q["quota_id"] == "access_budget" && q["provider_id"] == "agy")
            .expect("device request meter");
        assert_eq!(meter["used"], 1);
        std::fs::remove_file(fail).unwrap();
        let retry = post
            .try_clone()
            .unwrap()
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(retry.status(), reqwest::StatusCode::OK);
        assert!(retry.text().await.unwrap().contains("AGY_RESUME_OK"));
        let exhausted = post.json(&request).send().await.unwrap();
        assert_eq!(exhausted.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    }
}

fn enable_cache_warmup(config_path: &Path) {
    let mut config: Value =
        serde_json::from_slice(&std::fs::read(config_path).expect("read config"))
            .expect("config json");
    config["providers"][0]["cache_warmup"] = json!({
        "enabled": true,
        "interval_seconds": 30,
        "max_duration_seconds": 180,
    });
    std::fs::write(
        config_path,
        serde_json::to_vec(&config).expect("serialize config"),
    )
    .expect("write config");
}

async fn warmup_snapshot(address: SocketAddr) -> Value {
    reqwest::Client::new()
        .get(format!("http://{address}/v1/warmup"))
        .bearer_auth(AGY_CLIENT_KEY)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn agy_cache_warmup_reuses_the_resident_session() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let config = write_config(root);
    enable_cache_warmup(&config);
    let log = root.join("agy.log");
    let (_gateway, address) = start_gateway(root, &bin, &log, &[("TEST_AGY_CACHE", "100")]).await;
    let thread = "agy-warmup-thread";

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [user("warm this prefix")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");

    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let status = warmup_snapshot(address).await;
        let seen = status["cache"].as_array().is_some_and(|cache| {
            cache.iter().any(|entry| {
                entry["provider_id"] == "agy"
                    && entry["kind"] == "agy"
                    && entry["last_cache_read_tokens"]
                        .as_u64()
                        .is_some_and(|tokens| tokens > 0)
            })
        });
        if seen {
            break;
        }
        if Instant::now() >= deadline {
            let events = log_events(&log);
            let spawns = count_events(&events, "spawn");
            let inputs: Vec<Value> = events
                .iter()
                .filter(|event| event["event"] == "input")
                .map(|event| event["text"].clone())
                .collect();
            panic!(
                "warmup did not record a cache read: {status}; spawns={spawns} inputs={inputs:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let events = log_events(&log);
    assert_eq!(
        count_events(&events, "spawn"),
        1,
        "warmup must reuse the resident session: {events:?}"
    );

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [
                user("warm this prefix"),
                assistant("AGY_RESUME_OK"),
                user("second"),
            ],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");
    assert_eq!(count_events(&log_events(&log), "spawn"), 1);
}

#[tokio::test]
async fn agy_waits_for_the_cli_retry_after_an_error_step() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path();
    let bin = install_fake_cli(root);
    let _config = write_config(root);
    let log = root.join("agy.log");
    let (_gateway, address) =
        start_gateway(root, &bin, &log, &[("TEST_AGY_ERROR_ONCE", "1")]).await;
    let thread = "agy-retry-thread";

    let (status, body) = post_turn(
        address,
        Some(thread),
        json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [user("hello")],
        }),
    )
    .await;
    assert!(status.is_success(), "{status}: {body}");
    assert!(body.contains("AGY_RESUME_OK"), "{body}");
    assert_eq!(count_events(&log_events(&log), "spawn"), 1);
}
