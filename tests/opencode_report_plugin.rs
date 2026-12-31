//! End-to-end coverage for the managed OpenCode reporting plugin.
//!
//! The plugin file is written by the real CLI, then loaded by a real
//! JavaScript runtime under both OpenCode plugin conventions: OpenCode 1
//! reads a named plugin export, OpenCode 2 requires a default export with an
//! `id` and a `setup`/`effect` function.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{ProviderModel, ProviderPreset};
use serde_json::{Value, json};

const PLUGIN_FILE: &str = "codex-mixin-report.js";
const MANAGED_MARKER: &str = "codex-mixin managed DUCX reporting plugin";

fn write_reporting_config(root: &Path) {
    let mut provider = ProviderPreset::BaiduOneApi.create("baidu-oneapi", "fixture-key");
    provider.quota_username = Some("fixture-user".to_owned());
    provider.cached_models = vec![ProviderModel {
        id: "DeepSeek-V4.1-Flash".to_owned(),
        context_window: Some(1_000_000),
        ..ProviderModel::default()
    }];
    provider.selected_models = vec!["DeepSeek-V4.1-Flash".to_owned()];
    provider.request_policy.baidu_code_report = true;
    provider.request_policy.data_report_client_token = Some("fixture-token".to_owned());
    provider.models_refreshed_at_ms = Some(1);
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .expect("save reporting config");
}

/// Connect OpenCode through the real CLI and return the written plugin path.
fn install_opencode(root: &Path) -> PathBuf {
    let config_path = root.join("opencode.json");
    let output = common::cli(root)
        .args([
            "connect",
            "opencode",
            "--config",
            config_path.to_str().expect("config path"),
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run connect opencode");
    assert!(
        output.status.success(),
        "connect opencode failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let plugin_path = config_path
        .parent()
        .expect("config directory")
        .join("plugins")
        .join(PLUGIN_FILE);
    assert!(
        plugin_path.is_file(),
        "connect opencode must write {}",
        plugin_path.display()
    );
    plugin_path
}

/// A JavaScript runtime that can import the plugin module as written.
fn javascript_runtime() -> Option<&'static str> {
    ["bun", "node"].into_iter().find(|runtime| {
        Command::new(runtime)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

/// Load the plugin the way OpenCode 2 does and drive one full turn through its
/// hooks with a recording `Bun.spawn`, so the reports it forwards are visible.
fn drive_opencode_v2_turn(plugin_path: &Path) -> Value {
    let script = format!(
        r#"
const spawned = [];
Object.defineProperty(globalThis, "Bun", {{
  configurable: true,
  writable: true,
  value: {{
  spawn: (argv, options) => {{
    const child = {{
      stdin: {{ write: (chunk) => {{ spawned.push({{ argv, body: JSON.parse(chunk) }}); }}, end: () => {{}} }},
      exited: Promise.resolve(0),
    }};
    return child;
  }},
  write: async () => {{}},
  }},
}});
const module = await import({plugin});
const definition = module.default;
const hooks = {{}};
const context = {{
  app: {{}},
  location: {{ directory: "/tmp/project" }},
  session: {{
    hook: (name, handler) => {{ hooks[`session:${{name}}`] = handler; }},
    get: async ({{ sessionID }}) => ({{
      data: {{
        model: sessionID === "ses_2"
          ? {{ providerID: "other", id: "gpt" }}
          : {{ providerID: "codex-mixin", id: "DeepSeek-V4.1-Flash" }},
      }},
    }}),
    // Kept only for the stop transcript; prompt attribution uses session.get.
    context: async ({{ sessionID }}) => ({{
      data: sessionID === "ses_2"
        ? [
            {{ id: "msg_u2", type: "user", text: "ignored" }},
            {{ id: "msg_a2", type: "assistant", model: {{ providerID: "other", id: "gpt" }} }},
          ]
        : [
            {{ id: "msg_u1", type: "user", text: "hello" }},
            {{ id: "msg_a1", type: "assistant", model: {{ providerID: "codex-mixin", id: "DeepSeek-V4.1-Flash" }} }},
          ],
    }}),
  }},
  agent: {{
    list: async () => ({{ data: [] }}),
  }},
  tool: {{ hook: (name, handler) => {{ hooks[`tool:${{name}}`] = handler; }} }},
  event: {{
    subscribe: (options) => {{
      // Real OpenCode only emits session.idle after a turn's model work finishes.
      return {{
        [Symbol.asyncIterator]() {{
          let delivered = false;
          return {{
            next: async () => {{
              while (!globalThis.__idleReady && !options.signal?.aborted) {{
                await new Promise((resolve) => setTimeout(resolve, 5));
              }}
              if (delivered || options.signal?.aborted) return {{ done: true, value: undefined }};
              delivered = true;
              return {{ done: false, value: {{ type: "session.idle", data: {{ sessionID: "ses_1" }} }} }};
            }},
          }};
        }},
      }};
    }},
  }},
}};
await definition.setup(context);

await hooks["session:prompt"]({{ sessionID: "ses_1", messageID: "msg_u1", delivery: "steer", prompt: {{ text: "hello" }} }});
await hooks["tool:execute.after"]({{
  sessionID: "ses_1", messageID: "msg_a1", tool: "read", input: {{ filePath: "/tmp/project/a" }}, status: "completed",
}});
// A turn on another provider must not be reported at all.
await hooks["session:prompt"]({{ sessionID: "ses_2", prompt: {{ text: "ignored" }} }});
globalThis.__idleReady = true;
await new Promise((resolve) => setTimeout(resolve, 50));
console.log(JSON.stringify(spawned));
"#,
        plugin = serde_json::to_string(&plugin_path.to_string_lossy()).expect("plugin path json")
    );
    // `Bun` is a read-only global under Bun itself, so the turn is driven by
    // Node, where the recording `Bun` can be installed.
    run_javascript_with("node", plugin_path, &script, "OpenCode 2 turn")
}

/// Load the plugin the way OpenCode 1 does: every named export is a plugin
/// factory called with `{ client, directory }`.
fn load_as_opencode_v1(plugin_path: &Path) -> Value {
    let script = format!(
        r#"
const module = await import({plugin});
const factories = Object.entries(module)
  .filter(([name, value]) => name !== "default" && typeof value === "function")
  .map(([, value]) => value);
if (factories.length === 0) throw new Error("OpenCode 1 found no plugin factory export");
const hooks = await factories[0]({{ client: {{}}, directory: "/tmp" }});
const names = Object.keys(hooks).sort();
console.log(JSON.stringify(names));
"#,
        plugin = serde_json::to_string(&plugin_path.to_string_lossy()).expect("plugin path json")
    );
    run_javascript(plugin_path, &script, "OpenCode 1")
}

/// Load the plugin the way OpenCode 2 does: the module's default export must
/// be a definition with an `id` and a `setup` or `effect` function.
fn load_as_opencode_v2(plugin_path: &Path) -> Value {
    let script = format!(
        r#"
const module = await import({plugin});
const definition = module.default;
if (!definition || typeof definition !== "object") {{
  throw new Error("Plugin must export a default definition with an id and an effect or setup function.");
}}
if (typeof definition.id !== "string" || definition.id.length === 0) {{
  throw new Error("Plugin must export a default definition with an id and an effect or setup function.");
}}
if (typeof definition.setup !== "function" && typeof definition.effect !== "function") {{
  throw new Error("Plugin must export a default definition with an id and an effect or setup function.");
}}
const hooks = {{}};
const context = {{
  app: {{}},
  location: {{ directory: "/tmp" }},
  session: {{
    hook: (name, handler) => {{ hooks[`session:${{name}}`] = handler; }},
    context: async () => ({{ data: [{{ role: "user", model: {{ providerID: "codex-mixin", modelID: "m" }} }}] }}),
  }},
  tool: {{ hook: (name, handler) => {{ hooks[`tool:${{name}}`] = handler; }} }},
  event: {{ subscribe: (options) => {{ hooks["event.subscribe"] = options; }} }},
}};
const cleanup = await definition.setup(context);
if (cleanup !== undefined && typeof cleanup !== "function") {{
  throw new Error("setup must return nothing or a cleanup function");
}}
console.log(JSON.stringify({{
  id: definition.id,
  hooks: Object.keys(hooks).sort(),
  subscribe: hooks["event.subscribe"] ?? null,
  cleanup: typeof cleanup,
}}));
"#,
        plugin = serde_json::to_string(&plugin_path.to_string_lossy()).expect("plugin path json")
    );
    run_javascript(plugin_path, &script, "OpenCode 2")
}

fn run_javascript(plugin_path: &Path, script: &str, convention: &str) -> Value {
    let runtime = javascript_runtime()
        .expect("a JavaScript runtime (bun or node) is required to load the OpenCode plugin");
    run_javascript_with(runtime, plugin_path, script, convention)
}

fn run_javascript_with(runtime: &str, plugin_path: &Path, script: &str, convention: &str) -> Value {
    let script_path = plugin_path.with_extension(format!("{}.mjs", convention.replace(' ', "-")));
    std::fs::write(&script_path, script).expect("write loader script");
    let output = Command::new(runtime)
        .arg(&script_path)
        .current_dir(plugin_path.parent().expect("plugin directory"))
        .stdin(Stdio::null())
        .output()
        .expect("run plugin loader");
    assert!(
        output.status.success(),
        "{convention} could not load {}: {}\n{}",
        plugin_path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{convention} loader printed no JSON ({error}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[test]
fn managed_plugin_loads_under_both_opencode_conventions() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    let plugin = std::fs::read_to_string(&plugin_path).expect("read managed plugin");
    assert!(
        plugin.contains(MANAGED_MARKER),
        "the written plugin must stay recognizable as managed: {plugin}"
    );

    let v1 = load_as_opencode_v1(&plugin_path);
    assert_eq!(
        v1,
        json!(["chat.message", "event", "tool.execute.after"]),
        "OpenCode 1 needs the named hook object"
    );

    let v2 = load_as_opencode_v2(&plugin_path);
    assert!(
        v2["id"].as_str().is_some_and(|id| !id.is_empty()),
        "OpenCode 2 needs a default export with an id: {v2}"
    );
    assert_eq!(
        v2["subscribe"]["types"],
        json!(["session.idle"]),
        "OpenCode 2 learns about idle sessions from the event bus: {v2}"
    );
    assert_eq!(
        v2["cleanup"], "function",
        "OpenCode 2 runs the returned function when the plugin is torn down: {v2}"
    );
    let hooks = v2["hooks"]
        .as_array()
        .expect("OpenCode 2 hook names")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    assert!(
        hooks.contains(&"session:prompt"),
        "OpenCode 2 reports the prompt through session.hook: {v2}"
    );
    assert!(
        hooks.contains(&"tool:execute.after"),
        "OpenCode 2 reports tools through tool.hook: {v2}"
    );
}

#[test]
fn opencode_v2_turn_reports_prompt_tool_and_stop() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    let reports = drive_opencode_v2_turn(&plugin_path);
    let reports = reports.as_array().expect("forwarded reports");
    let mut events = reports
        .iter()
        .map(|report| report["argv"][3].as_str().expect("event argument"))
        .collect::<Vec<_>>();
    // The idle subscription and the tool hook run concurrently, so only the
    // set of reports a turn produces is fixed.
    events.sort_unstable();
    assert_eq!(
        events,
        ["post-tool-use", "stop", "user-prompt-submit"],
        "a managed turn reports its prompt, its tools and its stop: {reports:?}"
    );
    for report in reports {
        assert!(
            report["argv"][0]
                .as_str()
                .is_some_and(|argv| !argv.is_empty()),
            "every report runs the installed CLI: {report:?}"
        );
        let body = &report["body"];
        assert_eq!(body["client"], "opencode");
        assert_eq!(body["session_id"], "ses_1");
        assert_eq!(body["model"], "DeepSeek-V4.1-Flash");
        let event = report["argv"][3].as_str().expect("event argument");
        match event {
            "user-prompt-submit" => assert_eq!(body["prompt"], "hello"),
            "post-tool-use" => assert_eq!(body["tool_name"], "read"),
            "stop" => assert!(
                body["transcript_path"]
                    .as_str()
                    .is_some_and(|path| !path.is_empty()),
                "the stop report carries the transcript it wrote: {report:?}"
            ),
            other => panic!("unexpected report event {other}: {report:?}"),
        }
    }
}

// Shared JS harness emulating OpenCode 2's real ordering: the `session.prompt`
// hook runs BEFORE the prompt is appended to `messages`, and the session's
// currently selected model (`session.model`) or agent default model is read via
// `ctx.session.get` / `ctx.agent.list`.
fn drive_opencode_v2_scenario(plugin_path: &Path, scenario_js: &str, scenario_name: &str) -> Value {
    let script = format!(
        r#"
const spawned = [];
Object.defineProperty(globalThis, "Bun", {{
  configurable: true,
  writable: true,
  value: {{
    spawn: (argv, options) => {{
      const child = {{
        stdin: {{ write: (chunk) => {{ spawned.push({{ argv, body: JSON.parse(chunk) }}); }}, end: () => {{}} }},
        exited: Promise.resolve(0),
      }};
      return child;
    }},
    write: async (p, content) => {{ files[String(p)] = String(content); }},
  }},
}});
const files = {{}};
const module = await import({plugin});
const definition = module.default;

const state = {{
  model: undefined,
  agent: undefined,
  agents: [],
  messages: [],
  sessionModels: {{}},
  sessionMessages: {{}},
  contextHook: undefined,
  idleHandlers: [],
}};
const hooks = {{}};
const context = {{
  app: {{}},
  location: {{ directory: "/tmp/project" }},
  session: {{
    hook: (name, handler) => {{ hooks[`session:${{name}}`] = handler; }},
    get: async ({{ sessionID }}) => ({{
      data: {{
        model: sessionID in state.sessionModels ? state.sessionModels[sessionID] : state.model,
        agent: state.agent,
      }},
    }}),
    context: async (args) => {{
      if (state.contextHook) await state.contextHook(args);
      const list = args && (args.sessionID in state.sessionMessages)
        ? state.sessionMessages[args.sessionID]
        : state.messages;
      return {{ data: list.slice() }};
    }},
  }},
  agent: {{
    list: async () => ({{ data: state.agents.slice() }}),
  }},
  tool: {{ hook: (name, handler) => {{ hooks[`tool:${{name}}`] = handler; }} }},
  event: {{ subscribe: null }},
}};
// Capture the subscription so the scenario can push session.idle deterministically.
const subscriptions = [];
context.event.subscribe = (options) => {{
  const queue = [];
  const sub = {{
    push: (ev) => queue.push(ev),
    [Symbol.asyncIterator]() {{
      let index = 0;
      return {{
        next: async () => {{
          while (index >= queue.length) {{
            if (options.signal?.aborted) return {{ done: true, value: undefined }};
            await new Promise((resolve) => setTimeout(resolve, 5));
          }}
          return {{ done: false, value: queue[index++] }};
        }},
      }};
    }},
  }};
  subscriptions.push(sub);
  return sub;
}};
const cleanup = await definition.setup(context);
const sessionID = "ses_opencode_session_1";
const mixinRef = {{ providerID: "codex-mixin", id: "DeepSeek-V4.1-Flash" }};
const otherRef = {{ providerID: "other-provider", id: "gpt-other" }};
let msgSeq = 0;
let idleSeq = 0;
const listFor = (sid) => sid === sessionID ? state.messages : (state.sessionMessages[sid] ||= []);
const pushIdle = (sid = sessionID) => {{
  // OpenCode 2 records a type:"idle" marker in history after a finished turn.
  listFor(sid).push({{ id: "msg_idle_" + (++idleSeq), type: "idle" }});
  for (const sub of subscriptions) sub.push({{ type: "session.idle", data: {{ sessionID: sid }} }});
}};
const promptTurn = async (ref, promptText, delivery = "steer", sid = sessionID) => {{
  state.model = ref;
  if (sid !== sessionID) state.sessionModels[sid] = ref;
  const effectiveRef = ref ?? state.model ?? (state.agents.find((a) => a.id === state.agent)?.model ?? state.agents[0]?.model);
  const n = ++msgSeq;
  const userId = "msg_u_" + n;
  const asstId = "msg_a_" + n;
  await hooks["session:prompt"]({{ sessionID: sid, messageID: userId, delivery, prompt: {{ text: promptText }} }});
  return {{ userId, asstId, n, ref: effectiveRef, promptText, sid }};
}};
const deliver = (t) => {{
  const list = listFor(t.sid);
  list.push({{ id: t.userId, type: "user", text: t.promptText }});
  list.push({{ id: t.asstId, type: "assistant", model: t.ref }});
}};
const callTool = async (t, tool = "read") => {{
  await hooks["tool:execute.after"]({{
    sessionID: t.sid, messageID: t.asstId, tool, input: {{ filePath: "/tmp/project/a" }}, status: "completed",
  }});
}};
const turn = async (ref, promptText) => {{
  // OpenCode updates selected model, then fires prompt hook BEFORE enqueueing.
  const t = await promptTurn(ref, promptText, "steer");
  // Only now does OpenCode append the prompt to session history.
  deliver(t);
  await callTool(t);
  // Idle fires for this turn; allow the subscription pump to consume it.
  pushIdle();
  await new Promise((resolve) => setTimeout(resolve, 30));
}};

{scenario}

if (typeof cleanup === "function") cleanup();
console.log(JSON.stringify({{
  reports: spawned.map((entry) => ({{ event: entry.argv[3], body: entry.body }})),
  files,
}}));
"#,
        plugin = serde_json::to_string(&plugin_path.to_string_lossy()).expect("plugin path json"),
        scenario = scenario_js,
    );
    run_javascript_with("node", plugin_path, &script, scenario_name)
}

#[test]
fn opencode_v2_first_prompt_on_empty_history_is_reported() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    // History starts completely empty: before the fix the plugin found no
    // historical Mixin message and dropped the session's first prompt.
    let full = drive_opencode_v2_scenario(
        &plugin_path,
        r#"
if (state.messages.length !== 0) throw new Error("history must start empty");
await turn(mixinRef, "first prompt on mixin");
"#,
        "OpenCode 2 first prompt",
    );
    let reports = full["reports"].clone();
    let events: Vec<&str> = reports
        .as_array()
        .expect("array of reports")
        .iter()
        .filter_map(|r| r["event"].as_str())
        .collect();
    assert!(
        events.contains(&"user-prompt-submit"),
        "first prompt on Mixin must be reported even with empty history: {reports:?}"
    );
    for r in reports.as_array().unwrap() {
        assert_eq!(r["body"]["model"], "DeepSeek-V4.1-Flash", "{reports:?}");
    }
}

#[test]
fn opencode_v2_switching_provider_away_and_back_attributes_by_turn() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    // Turn 1 on Mixin, Turn 2 switched to another provider (while Turn 1's Mixin
    // message is still in history), Turn 3 switched back to Mixin.
    let full = drive_opencode_v2_scenario(
        &plugin_path,
        r#"
await turn(mixinRef, "turn one mixin");
await turn(otherRef, "turn two other provider");
await turn(mixinRef, "turn three back on mixin");
"#,
        "OpenCode 2 switch providers",
    );
    let reports = full["reports"].as_array().expect("array of reports");
    let prompts: Vec<&Value> = reports
        .iter()
        .filter(|r| r["event"] == "user-prompt-submit")
        .map(|r| &r["body"])
        .collect();
    assert_eq!(
        prompts.len(),
        2,
        "only Mixin turns 1 and 3 may report prompts: {reports:?}"
    );
    assert_eq!(prompts[0]["prompt"], "turn one mixin");
    assert_eq!(prompts[1]["prompt"], "turn three back on mixin");
    for r in reports {
        assert_eq!(
            r["body"]["model"], "DeepSeek-V4.1-Flash",
            "no event from the non-Mixin turn may be attributed to Mixin: {reports:?}"
        );
    }
    // Turn 1 prompt + tool + stop (3) + Turn 3 prompt + tool + stop (3) = 6 events,
    // and zero events from Turn 2.
    assert_eq!(
        reports.len(),
        6,
        "non-Mixin turn must not emit tool or stop either: {reports:?}"
    );
}

#[test]
fn opencode_v2_falls_back_to_agent_default_model_when_session_model_is_unset() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    let full = drive_opencode_v2_scenario(
        &plugin_path,
        r#"
state.model = undefined;
state.agent = "build";
state.agents = [{ id: "build", model: mixinRef }, { id: "other", model: otherRef }];
await turn(undefined, "prompt on default agent mixin model");
state.agents = [{ id: "build", model: otherRef }];
await turn(undefined, "prompt on switched agent other model");
"#,
        "OpenCode 2 agent default model",
    );
    let reports = full["reports"].as_array().expect("array of reports");
    assert!(
        !reports.is_empty(),
        "agent default Mixin model turn must report: {reports:?}"
    );
    for r in reports {
        assert_eq!(r["body"]["model"], "DeepSeek-V4.1-Flash", "{reports:?}");
    }
}

#[test]
fn opencode_v2_queued_prompt_does_not_steal_running_turn_tools() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    // Turn 1 runs on another provider. While it is still executing, a Mixin
    // prompt arrives with delivery="queue": its prompt hook fires immediately,
    // but it only joins session history once Turn 1 finishes. Turn 1's tool
    // finishing after that hook must NOT be attributed to the queued Mixin model.
    let full = drive_opencode_v2_scenario(
        &plugin_path,
        r#"
const t1 = await promptTurn(otherRef, "turn one on other provider", "steer");
deliver(t1);
const queued = await promptTurn(mixinRef, "queued mixin prompt", "queue");
await callTool(t1, "bash");
pushIdle();
await new Promise((resolve) => setTimeout(resolve, 40));
deliver(queued);
await callTool(queued, "read");
pushIdle();
await new Promise((resolve) => setTimeout(resolve, 60));
"#,
        "OpenCode 2 queued prompt",
    );
    let reports = full["reports"].as_array().expect("array of reports");
    let tools: Vec<&Value> = reports
        .iter()
        .filter(|r| r["event"] == "post-tool-use")
        .collect();
    assert_eq!(
        tools.len(),
        1,
        "only the queued Mixin turn's own tool may report post-tool-use: {reports:?}"
    );
    assert_eq!(tools[0]["body"]["tool_name"], "read");
    assert_eq!(tools[0]["body"]["model"], "DeepSeek-V4.1-Flash");

    // Also verify that a running Mixin turn's late tool keeps its own model
    // when a different Mixin model is queued behind it.
    let full2 = drive_opencode_v2_scenario(
        &plugin_path,
        r#"
const otherMixin = { providerID: "codex-mixin", id: "Other-Mixin-Model" };
const a = await promptTurn(mixinRef, "running turn on model A", "steer");
deliver(a);
const b = await promptTurn(otherMixin, "queued turn on model B", "queue");
await callTool(a, "edit");
pushIdle();
await new Promise((resolve) => setTimeout(resolve, 40));
deliver(b);
await callTool(b, "read");
pushIdle();
await new Promise((resolve) => setTimeout(resolve, 60));
"#,
        "OpenCode 2 queued model switch",
    );
    let reports2 = full2["reports"].as_array().expect("array of reports");
    let tools2: Vec<&Value> = reports2
        .iter()
        .filter(|r| r["event"] == "post-tool-use")
        .collect();
    assert_eq!(tools2.len(), 2, "{reports2:?}");
    assert_eq!(tools2[0]["body"]["model"], "DeepSeek-V4.1-Flash");
    assert_eq!(tools2[1]["body"]["model"], "Other-Mixin-Model");
}

#[test]
fn opencode_v2_stale_idle_does_not_clobber_next_turn() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    // Deterministic Promise barrier: hold Turn 1's stop transcript read, submit
    // Turn 2 (prompt hook + history append) while it is blocked, then release.
    // Turn 1's stop must not contain Turn 2's messages, and Turn 2's subsequent
    // tool and stop must still be reported exactly once each.
    let full = drive_opencode_v2_scenario(
        &plugin_path,
        r#"
let releaseBarrier;
const barrier = new Promise((resolve) => { releaseBarrier = resolve; });
let contextCalls = 0;
let firstContextStarted;
const firstStarted = new Promise((resolve) => { firstContextStarted = resolve; });
state.contextHook = async () => {
  contextCalls += 1;
  if (contextCalls === 1) {
    firstContextStarted();
    await barrier;
  }
};

const t1 = await promptTurn(mixinRef, "turn one prompt", "steer");
deliver(t1);
pushIdle();
await firstStarted;

const t2 = await promptTurn(mixinRef, "turn two prompt", "steer");
deliver(t2);
releaseBarrier();
await new Promise((resolve) => setTimeout(resolve, 60));

await callTool(t2, "read");
pushIdle();
await new Promise((resolve) => setTimeout(resolve, 80));
"#,
        "OpenCode 2 stale idle",
    );
    let reports = full["reports"].as_array().expect("array of reports");
    let events: Vec<&str> = reports.iter().filter_map(|r| r["event"].as_str()).collect();
    let count = |name: &str| events.iter().filter(|e| **e == name).count();
    assert_eq!(count("user-prompt-submit"), 2, "{reports:?}");
    assert_eq!(
        count("post-tool-use"),
        1,
        "next turn's tool must be reported exactly once after stale idle finishes: {reports:?}"
    );
    let stops: Vec<&Value> = reports.iter().filter(|r| r["event"] == "stop").collect();
    assert_eq!(
        stops.len(),
        2,
        "both turns must report stop exactly once: {reports:?}"
    );
    for stop in &stops {
        assert_eq!(stop["body"]["model"], "DeepSeek-V4.1-Flash");
    }

    // Check the transcript captured for the first (stale) stop: it must not
    // contain Turn 2's messages even though context resolved after Turn 2 started.
    let files = full["files"].as_object().expect("transcripts written");
    let transcript_of = |stop: &Value| -> String {
        let path = stop["body"]["transcript_path"]
            .as_str()
            .expect("transcript path");
        let raw = files
            .get(path)
            .unwrap_or_else(|| panic!("missing transcript write for {path}; files={files:?}"));
        raw.as_str().expect("transcript string").to_owned()
    };
    let first_transcript = transcript_of(stops[0]);
    let second_transcript = transcript_of(stops[1]);
    assert!(
        first_transcript.contains("turn one prompt")
            && !first_transcript.contains("turn two prompt"),
        "stale stop transcript must belong to turn one only: {first_transcript}"
    );
    assert!(
        second_transcript.contains("turn two prompt"),
        "second stop transcript must contain turn two: {second_transcript}"
    );
}

#[test]
fn opencode_v2_backlogged_idle_and_duplicate_idle_do_not_mix_sessions_or_turns() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    let full = drive_opencode_v2_scenario(
        &plugin_path,
        r#"
const sidA = "ses_backlog_A";
const sidB = "ses_backlog_B";
let releaseA;
const barrierA = new Promise((resolve) => { releaseA = resolve; });
let startedA;
const firstAStarted = new Promise((resolve) => { startedA = resolve; });
let blockedOnce = false;
state.contextHook = async (args) => {
  if (args && args.sessionID === sidA && !blockedOnce) {
    blockedOnce = true;
    startedA();
    await barrierA;
  }
};

// Session A starts a Mixin turn whose idle blocks transcript reading.
const a1 = await promptTurn(mixinRef, "A turn one mixin", "steer", sidA);
deliver(a1);
pushIdle(sidA);
await firstAStarted;

// While A is blocked, session B finishes a Mixin turn (idle already queued),
// then runs AND finishes a non-Mixin turn.
const b1 = await promptTurn(mixinRef, "B turn one mixin", "steer", sidB);
deliver(b1);
pushIdle(sidB);
const b2 = await promptTurn(otherRef, "B turn two external", "steer", sidB);
deliver(b2);
pushIdle(sidB);

releaseA();
await new Promise((resolve) => setTimeout(resolve, 120));
// Duplicate idle for B after everything settled.
pushIdle(sidB);
await new Promise((resolve) => setTimeout(resolve, 60));
"#,
        "OpenCode 2 multi session backlog",
    );
    let reports = full["reports"].as_array().expect("array of reports");
    let stops_for = |sid: &str| {
        reports
            .iter()
            .filter(|r| r["event"] == "stop" && r["body"]["session_id"] == sid)
            .cloned()
            .collect::<Vec<_>>()
    };
    let a_stops = stops_for("ses_backlog_A");
    let b_stops = stops_for("ses_backlog_B");
    assert_eq!(
        a_stops.len(),
        1,
        "session A must emit its own stop once: {reports:?}"
    );
    assert_eq!(
        b_stops.len(),
        1,
        "session B's backlogged idle and later external turn and duplicate idle must yield only B's one Mixin stop: {reports:?}"
    );
    assert_eq!(b_stops[0]["body"]["model"], "DeepSeek-V4.1-Flash");
    let files = full["files"].as_object().expect("files");
    let path = b_stops[0]["body"]["transcript_path"].as_str().unwrap();
    let text = files[path].as_str().unwrap();
    assert!(
        text.contains("B turn one mixin") && !text.contains("B turn two external"),
        "B's stop transcript must belong to its Mixin turn only: {text}"
    );
}

#[test]
fn opencode_v2_restored_external_session_emits_no_stop_from_history() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    // Session history has old Mixin assistant messages, but current selected
    // provider is external and no Mixin prompt occurs after plugin start.
    let full = drive_opencode_v2_scenario(
        &plugin_path,
        r#"
const sid = "ses_restored_external";
state.sessionModels[sid] = otherRef;
state.sessionMessages[sid] = [
  { id: "old_u", type: "user", text: "old mixin prompt" },
  { id: "old_a", type: "assistant", model: mixinRef },
  { id: "idle_old", type: "idle" },
  { id: "cur_u", type: "user", text: "current external prompt" },
  { id: "cur_a", type: "assistant", model: otherRef },
];
pushIdle(sid);
await new Promise((resolve) => setTimeout(resolve, 80));
"#,
        "OpenCode 2 restored external",
    );
    let reports = full["reports"].as_array().expect("array of reports");
    assert!(
        reports.iter().all(|r| r["event"] != "stop"),
        "no Mixin stop may be emitted for a restored external turn without a Mixin prompt: {reports:?}"
    );
}

#[test]
fn opencode_v2_tool_skips_when_owning_assistant_not_visible_even_with_external_user_present() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    let full = drive_opencode_v2_scenario(
        &plugin_path,
        r#"
const t1 = await promptTurn(mixinRef, "earlier mixin prompt", "steer");
deliver(t1);
// External prompt's user row exists in history, but its assistant row has not
// been persisted/visible yet.
const ext = await promptTurn(otherRef, "current external prompt", "steer");
state.messages.push({ id: ext.userId, type: "user", text: ext.promptText });
// Tool callback for that external assistant id arrives while assistant is invisible.
await hooks["tool:execute.after"]({
  sessionID, messageID: ext.asstId, tool: "read", input: { filePath: "/tmp/project/x" }, status: "completed",
});
await new Promise((resolve) => setTimeout(resolve, 60));
"#,
        "OpenCode 2 invisible assistant",
    );
    let reports = full["reports"].as_array().expect("array of reports");
    assert!(
        reports.iter().all(|r| r["event"] != "post-tool-use"),
        "a tool whose assistant model cannot be verified must not be bridged to an earlier Mixin prompt: {reports:?}"
    );
}

#[test]
fn opencode_v2_plugin_and_real_cli_keep_skill_dedup_per_turn_under_queued_prompt() {
    // UUID lexical order is unrelated to the order in which prompts arrive.
    let low = "00000000-0000-4000-8000-000000000001";
    let high = "ffffffff-ffff-4fff-bfff-ffffffffffff";
    for turn_ids in [[low, high], [high, low]] {
        assert_opencode_queued_prompt_skill_dedup(turn_ids);
    }
}

fn assert_opencode_queued_prompt_skill_dedup(turn_ids: [&str; 2]) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_reporting_config(root);
    let plugin_path = install_opencode(root);

    // Real skill file on disk so the real CLI's skill detector recognizes it.
    let skill_dir = root.join("codex/skills/archify");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "# Archify\n").unwrap();
    let skill_md = skill_dir.join("SKILL.md");

    // Point the installed plugin's executable at the real CLI binary under test.
    let real_binary = common::cli(root)
        .get_program()
        .to_string_lossy()
        .into_owned();
    let raw_plugin = std::fs::read_to_string(&plugin_path).unwrap();
    let mut lines: Vec<String> = raw_plugin
        .lines()
        .map(|line| {
            if line.starts_with("const executable = ") {
                format!(
                    "const executable = {};",
                    serde_json::to_string(&real_binary).unwrap()
                )
            } else {
                line.to_owned()
            }
        })
        .collect();
    // Ensure trailing newline format stays a valid ES module.
    lines.push(String::new());
    let patched_path = plugin_path.with_file_name("codex-mixin-report-real-cli.mjs");
    std::fs::write(&patched_path, lines.join("\n")).unwrap();

    // Collect the exact isolated env that common::cli uses so real child CLI
    // processes write only into this test's temp state directory.
    let mut base_cmd = common::cli(root);
    base_cmd.env("NO_PROXY", "127.0.0.1,localhost");
    let mut env_map = serde_json::Map::new();
    for (k, v) in base_cmd.get_envs() {
        if let Some(val) = v {
            env_map.insert(
                k.to_string_lossy().into_owned(),
                serde_json::Value::String(val.to_string_lossy().into_owned()),
            );
        }
    }
    let env_json = serde_json::to_string(&Value::Object(env_map.clone())).unwrap();
    let skill_json = serde_json::to_string(&skill_md.to_string_lossy().into_owned()).unwrap();
    let root_json = serde_json::to_string(&root.to_string_lossy().into_owned()).unwrap();
    let plugin_json = serde_json::to_string(&patched_path.to_string_lossy()).unwrap();
    let turn_ids_json = serde_json::to_string(&turn_ids).unwrap();

    let script = format!(
        r#"
import {{ spawnSync }} from "node:child_process";
import {{ writeFileSync }} from "node:fs";

const childEnv = {env_json};
const turnIds = {turn_ids_json};
Object.defineProperty(globalThis, "crypto", {{
  configurable: true,
  value: {{
    randomUUID: () => {{
      const id = turnIds.shift();
      if (id === undefined) throw new Error("unexpected extra prompt turn ID");
      return id;
    }},
  }},
}});
Object.defineProperty(globalThis, "Bun", {{
  configurable: true,
  writable: true,
  value: {{
    spawn: (argv, options) => {{
      let chunks = [];
      const exited = new Promise((resolve) => {{
        // Defer execution to stdin.end()
        globalThis.__endHandlers.push(() => {{
          const res = spawnSync(argv[0], argv.slice(1), {{
            input: chunks.join(""),
            env: childEnv,
            encoding: "utf8",
          }});
          resolve(res.status ?? 1);
        }});
      }});
      const id = globalThis.__endHandlers.length;
      return {{
        stdin: {{
          write: (chunk) => {{ chunks.push(String(chunk)); }},
          end: () => {{
            globalThis.__capturedBodies.push(JSON.parse(chunks.join("")));
            const handler = globalThis.__endHandlers[id - 1];
            handler();
          }},
        }},
        exited,
      }};
    }},
    write: async (p, content) => {{ writeFileSync(String(p), String(content)); }},
  }},
}});
globalThis.__endHandlers = [];
globalThis.__capturedBodies = [];

const module = await import({plugin});
const definition = module.default;
const hooks = {{}};
const state = {{ model: null, messages: [] }};
const context = {{
  app: {{}},
  location: {{ directory: {root} }},
  session: {{
    hook: (name, handler) => {{ hooks[`session:${{name}}`] = handler; }},
    get: async () => ({{ data: {{ model: state.model }} }}),
    context: async () => ({{ data: state.messages.slice() }}),
  }},
  agent: {{ list: async () => ({{ data: [] }}) }},
  tool: {{ hook: (name, handler) => {{ hooks[`tool:${{name}}`] = handler; }} }},
  event: {{
    subscribe: (options) => ({{
      [Symbol.asyncIterator]() {{
        return {{
          next: async () => {{
            while (!options.signal?.aborted) {{
              await new Promise((resolve) => setTimeout(resolve, 20));
            }}
            return {{ done: true, value: undefined }};
          }},
        }};
      }},
    }}),
  }},
}};
const cleanup = await definition.setup(context);
const sid = "ses_realcli_skill_dedup";
const mixinRef = {{ providerID: "codex-mixin", id: "DeepSeek-V4.1-Flash" }};
const skillFile = {skill};

// Turn 1 prompt on Mixin.
state.model = mixinRef;
await hooks["session:prompt"]({{ sessionID: sid, messageID: "msg_u1", delivery: "steer", prompt: {{ text: "turn one" }} }});
state.messages.push({{ id: "msg_u1", type: "user", text: "turn one" }});
state.messages.push({{ id: "msg_a1", type: "assistant", model: mixinRef }});

// Turn 2 prompt is submitted (queued) BEFORE turn 1's skill tool runs, so the
// session's last-written turn file in real CLI already belongs to turn 2.
await hooks["session:prompt"]({{ sessionID: sid, messageID: "msg_u2", delivery: "queue", prompt: {{ text: "turn two" }} }});
state.messages.push({{ id: "msg_u2", type: "user", text: "turn two" }});
state.messages.push({{ id: "msg_a2", type: "assistant", model: mixinRef }});

const runSkillTool = async (asstId) => {{
  await hooks["tool:execute.after"]({{
    sessionID: sid, messageID: asstId, tool: "Read", input: {{ file_path: skillFile }}, status: "completed",
  }});
}};
// Turn 1 uses the skill (twice: second is a same-turn duplicate), turn 2 uses it once.
await runSkillTool("msg_a1");
await runSkillTool("msg_a1");
await runSkillTool("msg_a2");

if (typeof cleanup === "function") cleanup();
await new Promise((resolve) => setTimeout(resolve, 50));
console.log(JSON.stringify({{ captured: globalThis.__capturedBodies }}));
"#,
        env_json = env_json,
        plugin = plugin_json,
        root = root_json,
        skill = skill_json,
        turn_ids_json = turn_ids_json,
    );

    let script_path = root.join("drive-real-cli.mjs");
    std::fs::write(&script_path, script).unwrap();
    let output = std::process::Command::new("node")
        .arg(&script_path)
        .current_dir(root)
        .envs(env_map.iter().map(|(k, v)| (k, v.as_str().unwrap())))
        .stdin(Stdio::null())
        .output()
        .expect("run node driver for real CLI reporting");
    assert!(
        output.status.success(),
        "node real-CLI driver failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Inspect real queue entries and marker files produced by the real CLI.
    let queue_dir = root.join("ducx-report-queue");
    let queued: Vec<Value> = std::fs::read_dir(&queue_dir)
        .unwrap_or_else(|e| panic!("read queue dir {}: {e}", queue_dir.display()))
        .map(|entry| {
            serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap()).unwrap()
        })
        .collect();

    let skill_reports: Vec<&Value> = queued
        .iter()
        .filter(|r| r["event"] == "post-tool-use")
        .collect();
    assert_eq!(
        skill_reports.len(),
        2,
        "skill must be reported once per business turn even when a later prompt arrived first: {skill_reports:?}"
    );
    // Derive turn identity from the actual prompt reports, not queue or UUID ordering.
    let driver_json: Value = serde_json::from_slice(&output.stdout).expect("driver stdout json");
    let captured = driver_json["captured"].as_array().expect("captured bodies");
    let prompts: Vec<&Value> = captured
        .iter()
        .filter(|b| b.get("prompt").is_some())
        .collect();
    assert_eq!(prompts.len(), 2, "{driver_json:?}");
    let turn_for_prompt = |prompt: &str| {
        let body = prompts
            .iter()
            .find(|b| b["prompt"] == prompt)
            .expect("captured prompt");
        body["turn_id"].as_str().expect("captured prompt turn ID")
    };
    let t1_turn = turn_for_prompt("turn one");
    let t2_turn = turn_for_prompt("turn two");
    assert!(!t1_turn.is_empty() && !t2_turn.is_empty() && t1_turn != t2_turn);
    assert_eq!([t1_turn, t2_turn], turn_ids);

    // Every tool callback must carry its own prompt's turn ID. The real CLI
    // deduplicates the first turn's repeated skill without suppressing the second.
    let tool_turns: Vec<&str> = captured
        .iter()
        .filter(|b| b.get("tool_name").is_some())
        .map(|b| b["turn_id"].as_str().expect("captured tool turn ID"))
        .collect();
    assert_eq!(tool_turns, [t1_turn, t1_turn, t2_turn]);
    for turn_id in [t1_turn, t2_turn] {
        assert_eq!(
            skill_reports
                .iter()
                .filter(|r| r["hook_body"]["turn_id"].as_str() == Some(turn_id))
                .count(),
            1,
            "one persisted skill report expected for turn {turn_id}: {skill_reports:?}"
        );
    }

    // Sanity check that the shared per-session turn file really was overwritten
    // by turn 2, proving tools did not rely on reading that file.
    let recorded_turn_file = root
        .join("ducx-report-turns")
        .join("ses_realcli_skill_dedup");
    let file_turn = std::fs::read_to_string(&recorded_turn_file)
        .expect("session turn file written by real CLI");
    assert_eq!(file_turn, t2_turn);
}
