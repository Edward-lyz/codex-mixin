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
    // OpenCode 2 names the model on the session's own messages.
    context: async ({{ sessionID }}) => ({{
      data: sessionID === "ses_2"
        ? [{{ role: "user", model: {{ providerID: "other", modelID: "gpt" }} }}]
        : [{{ role: "user", model: {{ providerID: "codex-mixin", modelID: "DeepSeek-V4.1-Flash" }} }}],
    }}),
  }},
  tool: {{ hook: (name, handler) => {{ hooks[`tool:${{name}}`] = handler; }} }},
  event: {{
    subscribe: (options) => {{
      // Hand the idle event over once the plugin starts consuming, so the
      // report it forwards is observed.
      return {{
        [Symbol.asyncIterator]() {{
          let delivered = false;
          return {{
            next: async () => {{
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

await hooks["session:prompt"]({{ sessionID: "ses_1", prompt: {{ text: "hello" }} }});
await hooks["tool:execute.after"]({{
  sessionID: "ses_1", tool: "read", input: {{ filePath: "/tmp/project/a" }}, status: "completed",
}});
// A turn on another provider must not be reported at all.
await hooks["session:prompt"]({{ sessionID: "ses_2", prompt: {{ text: "ignored" }} }});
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
