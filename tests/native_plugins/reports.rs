//! Formal gateway activation reporting over API 1.1: an isolated CLI installs a
//! provider plugin, the real gateway process activates it, the plugin pushes
//! model load/tag/usage without a handler call, and `plugin status --json`
//! reads the stored report. Plain CLI commands and preflight never activate.
use super::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const PLUGIN_ID: &str = "report-fixture";
const PROVIDER_ID: &str = "reportfixture";
const SECRET_TOKEN: &str = "SECRET-REPORT-TOKEN-987654321";

const REPORT_FIXTURE: &str = r#"
import readline from 'node:readline';
import fs from 'node:fs';
import path from 'node:path';
let activation = null;
let handshake = null;
const pending = new Map();
let seq = 0;
function send(m) { process.stdout.write(JSON.stringify(m) + '\n'); }
function marker(name, value) {
  if (!activation || !activation.settings || !activation.settings.marker_dir) return;
  try {
    fs.appendFileSync(path.join(activation.settings.marker_dir, name), JSON.stringify(value) + '\n');
  } catch {}
}
function callHost(method, params) {
  return new Promise((resolve, reject) => {
    const id = 'p:r' + (++seq);
    pending.set(id, { resolve, reject });
    send({ jsonrpc: '2.0', id, method, params });
  });
}
const declared = {
  implemented_methods: ['provider.list_models', 'provider.prepare_request'],
  implemented_actions: [],
};
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  if (!line.trim()) return;
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  if (msg.id && pending.has(msg.id)) {
    const entry = pending.get(msg.id);
    pending.delete(msg.id);
    if (msg.error) entry.reject(msg.error);
    else entry.resolve(msg.result);
    return;
  }
  if (msg.method === 'plugin.handshake') {
    handshake = msg.params;
    send({
      jsonrpc: '2.0',
      id: msg.id,
      result: { api: msg.params.api, accepted: msg.params.offered, ...declared },
    });
    return;
  }
  if (msg.method === 'provider.list_models') {
    send({
      jsonrpc: '2.0',
      id: msg.id,
      result: { models: [{ id: 'm1', display_name: 'M1' }] },
    });
    return;
  }
  if (msg.method === 'provider.prepare_request') {
    send({ jsonrpc: '2.0', id: msg.id, result: { headers: {} } });
    return;
  }
  if (msg.method === 'plugin.activated') {
    activation = msg.params;
    marker('activated.jsonl', {
      ...msg.params,
      pid: process.pid,
      has_id: Object.prototype.hasOwnProperty.call(msg, 'id'),
      host_methods: handshake && handshake.host_methods,
      api: handshake && handshake.api,
    });
    (async () => {
      const provider = activation.provider_id;
      const out = {};
      try {
        out.load = await callHost('host.models.load', {
          activation_id: activation.activation_id, provider, loads: { m1: 125 },
        });
      } catch (e) { out.load_error = e; }
      try {
        out.tag = await callHost('host.models.tag', {
          activation_id: activation.activation_id, provider, tags: { m1: 'busy' },
        });
      } catch (e) { out.tag_error = e; }
      const call = {
        eventId: 'evt-1', kind: 'external', model: 'm1',
        input: 10, output: 5, cacheRead: 2, cacheWrite: 1, ms: 30, status: 'ok',
      };
      if (activation.accounts?.length) {
        out.accounts = {};
        for (const [index, account] of activation.accounts.entries()) {
          try {
            const scope = { activation_id: activation.activation_id, provider, account };
            out.accounts[account] = {
              load: await callHost('host.models.load', { ...scope, loads: { m1: index + 1 } }),
              tag: await callHost('host.models.tag', { ...scope, tags: { m1: 'slot-' + index } }),
              usage: await callHost('host.usage.report', { ...scope, call }),
            };
          } catch (error) { out.accounts[account] = { error }; }
        }
        try {
          await callHost('host.models.load', { activation_id: activation.activation_id, provider,
            account: 'acct_11111111111111111111111111111111', loads: { m1: 9 } });
        } catch (e) { out.foreign_account = e; }
        try {
          await callHost('host.models.load', { activation_id: activation.activation_id, provider: 'other-provider',
            account: activation.account_ref, loads: { m1: 9 } });
        } catch (e) { out.foreign_provider = e; }
      } else {
        try {
          await callHost('host.models.load', { activation_id: activation.activation_id, provider,
            account: 'acct_11111111111111111111111111111111', loads: { m1: 9 } });
        } catch (e) { out.no_account_grant = e; }
      }
      try {
        out.usage = await callHost('host.usage.report', {
          activation_id: activation.activation_id, provider, call,
        });
      } catch (e) { out.usage_error = e; }
      try {
        out.duplicate = await callHost('host.usage.report', {
          activation_id: activation.activation_id, provider, call,
        });
      } catch (e) { out.duplicate_error = e; }
      try {
        out.forged = await callHost('host.models.load', {
          activation_id: 'forged-id', provider, loads: { m1: 9 },
        });
      } catch (e) { out.forged_error = e; }
      try {
        out.parent_call = await callHost('host.models.load', {
          activation_id: activation.activation_id,
          call_id: '00000000-0000-0000-0000-000000000000',
          provider, loads: { m1: 9 },
        });
      } catch (e) { out.parent_call_error = e; }
      marker('results.jsonl', out);
    })();
    setTimeout(async () => {
      const provider = activation.provider_id;
      try {
        const result = await callHost('host.usage.report', {
          activation_id: activation.activation_id,
          provider,
          call: { eventId: 'evt-2', kind: 'external', model: 'm1', input: 1, output: 1, status: 'ok' },
        });
        marker('keepalive.jsonl', { ok: true, result });
      } catch (e) {
        marker('keepalive.jsonl', { ok: false, error: e });
      }
    }, 22000);
    const crashWatch = setInterval(() => {
      try {
        const trigger = path.join(activation.settings.marker_dir, 'crash-once');
        if (fs.existsSync(trigger)) {
          fs.unlinkSync(trigger);
          clearInterval(crashWatch);
          process.exit(1);
        }
      } catch {}
    }, 100);
    return;
  }
});
process.stdin.on('close', () => {
  try { marker('closed.jsonl', { at: Date.now() }); } catch {}
  process.exit(0);
});
"#;

fn free_loopback_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr")
}

fn json_lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("valid json line"))
        .collect()
}

async fn wait_until<F: Fn() -> bool>(what: &str, timeout: Duration, check: F) {
    let deadline = Instant::now() + timeout;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn report_plugin_dir(root: &Path) -> PathBuf {
    let dir = root.join("report-fixture-src");
    fs::create_dir_all(&dir).expect("plugin src dir");
    let manifest = json!({
        "schema_version": 2,
        "plugin_api": {"major": 1, "min_minor": 0, "max_minor": 1},
        "id": PLUGIN_ID,
        "name": "Report Fixture",
        "version": "1.0.0",
        "description": "Local activation reporting fixture",
        "kinds": ["provider"],
        "runtime": {"kind": "node_stdio", "entry": "main.mjs"},
        "requires": ["provider.http@1"],
        "optional": ["host.models.load@1", "host.models.tag@1", "host.usage.report@1"],
        "capabilities": {
            "provider": {
                "provider_id": PROVIDER_ID,
                "display_name": "Report Fixture",
                "protocol": "openai_chat",
                "base_url": "https://api.example.test/v1",
                "api_path": "/chat/completions"
            }
        },
        "permissions": {
            "secrets": "own_namespace",
            "upstream_origins": ["https://api.example.test"]
        },
        "settings_schema": [
            {"key": "marker_dir", "label": "Marker directory", "kind": "text"},
            {"key": "label", "label": "Label", "kind": "text", "default": "alpha"},
            {"key": "token", "label": "Token", "kind": "secret"}
        ],
        "ui": {"slots": [], "actions": []}
    });
    fs::write(
        dir.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(&manifest).expect("manifest"),
    )
    .expect("write manifest");
    fs::write(dir.join("main.mjs"), REPORT_FIXTURE).expect("write fixture");
    dir
}

#[tokio::test]
async fn reports_keep_authorized_named_accounts_separate() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let temp = tempfile::tempdir().expect("isolated home");
    let root = temp.path();
    let source = report_plugin_dir(root);
    let path = source.join("mixin-plugin.json");
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(&path).expect("fixture manifest")).unwrap();
    manifest["optional"]
        .as_array_mut()
        .unwrap()
        .push(json!("host.reports.accounts@1"));
    manifest["permissions"]["credentials"] = json!({"host.reports.accounts":["token"]});
    fs::write(&path, manifest.to_string()).unwrap();
    let markers = root.join("markers");
    fs::create_dir(&markers).unwrap();
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            source.to_str().unwrap(),
            "--json",
            "--grant",
            "provider.http@1",
            "--grant",
            "host.models.load@1",
            "--grant",
            "host.models.tag@1",
            "--grant",
            "host.usage.report@1",
            "--grant",
            "host.reports.accounts@1",
            "--grant-credential",
            "host.reports.accounts:token",
            "--grant-origin",
            "https://api.example.test",
        ],
        &[],
    )
    .await;
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            PLUGIN_ID,
            "--values-json",
            &json!({"marker_dir":markers}).to_string(),
            "--secrets-json=@env:REPORT_FIXTURE",
            "--json",
        ],
        &[("REPORT_FIXTURE", &json!({"token":SECRET_TOKEN}).to_string())],
    )
    .await;
    let import = root.join("second");
    fs::write(&import, "SYNTHETIC-ARCHIVED-SECRET").unwrap();
    run_cli_json(
        root,
        &[
            "plugin",
            "account",
            "import",
            "secondary",
            "--id",
            PLUGIN_ID,
            "--purpose",
            "token",
            "--file",
            import.to_str().unwrap(),
            "--json",
        ],
        &[],
    )
    .await;
    let addr = free_loopback_addr();
    let _gateway = common::Gateway(
        common::tokio_cli(root)
            .args(["serve", "--bind", &addr.to_string(), "--no-client-sync"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    wait_until("account reports", Duration::from_secs(15), || {
        markers.join("results.jsonl").is_file()
    })
    .await;
    let activation = json_lines(&markers.join("activated.jsonl"));
    let refs = activation[0]["accounts"]
        .as_array()
        .expect("opaque accounts");
    assert_eq!(refs.len(), 2);
    assert!(refs.contains(&activation[0]["account_ref"]));
    assert!(
        refs.iter()
            .all(|account| account.as_str().is_some_and(|id| id.starts_with("acct_")))
    );
    let outcomes = json_lines(&markers.join("results.jsonl"));
    assert_eq!(
        outcomes[0]["foreign_account"]["data"]["code"],
        "permission_denied"
    );
    assert_eq!(
        outcomes[0]["foreign_provider"]["data"]["code"],
        "permission_denied"
    );
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    let reports = &status["plugin_reports"][PLUGIN_ID];
    assert_eq!(reports["usage"]["calls"], 1);
    for (index, account) in refs.iter().enumerate() {
        let report = &reports["accounts"][account.as_str().unwrap()];
        assert_eq!(report["loads"]["m1"], (index + 1) as f64);
        assert_eq!(report["tags"]["m1"], format!("slot-{index}"));
        assert_eq!(report["usage"]["calls"], 1);
    }
    let serialized = status.to_string();
    assert!(
        !serialized.contains(SECRET_TOKEN) && !serialized.contains("SYNTHETIC-ARCHIVED-SECRET")
    );
    run_cli_json(
        root,
        &[
            "plugin",
            "account",
            "use",
            "secondary",
            "--id",
            PLUGIN_ID,
            "--purpose",
            "token",
            "--json",
        ],
        &[],
    )
    .await;
    let activations = markers.join("activated.jsonl");
    wait_until(
        "switched account activation",
        Duration::from_secs(15),
        || {
            json_lines(&activations)
                .last()
                .is_some_and(|next| next["account_ref"] != activation[0]["account_ref"])
        },
    )
    .await;
    let current = json_lines(&activations);
    let active = &current.last().expect("current activation")["account_ref"];
    assert!(refs.contains(active));
    run_cli_json(
        root,
        &[
            "plugin",
            "account",
            "remove",
            "secondary",
            "--id",
            PLUGIN_ID,
            "--purpose",
            "token",
            "--json",
        ],
        &[],
    )
    .await;
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    assert_eq!(
        status["plugin_reports"][PLUGIN_ID]["accounts"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn formal_gateway_activation_reports_models_usage_and_cli_stays_inert() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let src = report_plugin_dir(root);
    let markers = root.join("markers");
    fs::create_dir_all(&markers).expect("markers dir");

    let installed = run_cli_json(
        root,
        &[
            "plugin",
            "install",
            src.to_str().expect("src path"),
            "--json",
            "--grant",
            "provider.http@1",
            "--grant",
            "host.models.load@1",
            "--grant",
            "host.models.tag@1",
            "--grant",
            "host.usage.report@1",
            "--grant-origin",
            "https://api.example.test",
        ],
        &[],
    )
    .await;
    assert_eq!(
        installed["activation"]["api"],
        json!({"major": 1, "minor": 1})
    );
    assert_eq!(
        installed["activation"]["accepted"],
        json!([
            "host.models.load@1",
            "host.models.tag@1",
            "host.usage.report@1",
            "provider.http@1"
        ])
    );

    let values = json!({"marker_dir": markers.to_string_lossy()}).to_string();
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            PLUGIN_ID,
            "--values-json",
            &values,
            "--secrets-json",
            &json!({"token": SECRET_TOKEN}).to_string(),
            "--json",
        ],
        &[],
    )
    .await;

    // Preflight, install and ordinary CLI commands never send plugin.activated.
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    assert!(status.get("plugin_reports").is_none(), "{status}");
    assert!(
        !markers.join("activated.jsonl").exists(),
        "CLI install/preflight must not activate reporting"
    );

    let addr = free_loopback_addr();
    let mut command = common::tokio_cli(root);
    command
        .args(["serve", "--bind", &addr.to_string(), "--no-client-sync"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let _gateway = common::Gateway(command.spawn().expect("spawn isolated gateway"));
    let deadline = Instant::now() + Duration::from_secs(15);
    while tokio::time::timeout(
        Duration::from_millis(200),
        tokio::net::TcpStream::connect(addr),
    )
    .await
    .map_or(true, |result| result.is_err())
    {
        assert!(Instant::now() < deadline, "gateway did not listen");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    wait_until(
        "plugin activation and initial reports",
        Duration::from_secs(20),
        || markers.join("activated.jsonl").exists() && markers.join("results.jsonl").exists(),
    )
    .await;
    let activated = json_lines(&markers.join("activated.jsonl"));
    assert_eq!(activated.len(), 1, "{activated:?}");
    let activation = &activated[0];
    assert_eq!(
        activation["has_id"],
        json!(false),
        "notification must not carry an id"
    );
    assert_eq!(activation["provider_id"], json!(PROVIDER_ID));
    assert_eq!(activation["load_ttl_ms"], json!(300000));
    assert!(
        activation["activation_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(
        activation["host_methods"],
        json!(["host.models.load", "host.models.tag", "host.usage.report"])
    );
    assert_eq!(
        activation["settings"]["marker_dir"],
        json!(markers.to_string_lossy())
    );
    assert_eq!(activation["settings"]["label"], json!("alpha"));
    assert!(
        !serde_json::to_string(&activated)
            .expect("activation json")
            .contains(SECRET_TOKEN)
    );

    let results = json_lines(&markers.join("results.jsonl"));
    assert_eq!(results.len(), 1, "{results:?}");
    let result = &results[0];
    assert_eq!(result["load"], json!({"accepted": 1}), "{result}");
    assert_eq!(result["tag"], json!({"accepted": 1}), "{result}");
    assert_eq!(result["usage"], json!({"duplicate": false}), "{result}");
    assert_eq!(result["duplicate"], json!({"duplicate": true}), "{result}");
    assert_eq!(
        result["no_account_grant"]["data"]["code"],
        "permission_denied"
    );
    assert_eq!(
        result["forged_error"]["data"]["code"],
        json!("permission_denied"),
        "{result}"
    );
    assert_eq!(
        result["parent_call_error"]["data"]["code"],
        json!("invalid_input"),
        "{result}"
    );

    // Read the real persisted report from a separate ordinary CLI invocation.
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    let report = &status["plugin_reports"][PLUGIN_ID];
    assert_eq!(report["loads"]["m1"], json!(125.0), "{status}");
    assert_eq!(report["tags"]["m1"], json!("busy"), "{status}");
    assert_eq!(report["usage"]["calls"], json!(1), "{status}");
    assert_eq!(report["usage"]["input"], json!(10), "{status}");
    assert_eq!(report["usage"]["output"], json!(5), "{status}");
    assert_eq!(report["usage"]["cache_read"], json!(2), "{status}");
    assert_eq!(report["usage"]["cache_write"], json!(1), "{status}");
    assert_eq!(
        status["plugin_reports"]
            .to_string()
            .matches("evt-2")
            .count(),
        0
    );

    // A second event after >20s proves the idle reaper did not reclaim the
    // activation connection even though no handler call occurred in between.
    wait_until(
        "keepalive report after idle TTL",
        Duration::from_secs(30),
        || markers.join("keepalive.jsonl").exists(),
    )
    .await;
    let keepalive = json_lines(&markers.join("keepalive.jsonl"));
    assert_eq!(keepalive[0]["ok"], json!(true), "{keepalive:?}");
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    assert_eq!(
        status["plugin_reports"][PLUGIN_ID]["usage"]["calls"],
        json!(2),
        "{status}"
    );
    assert_eq!(
        json_lines(&markers.join("activated.jsonl")).len(),
        1,
        "ordinary CLI commands must never activate reporting"
    );

    // The activated sidecar is restarted (bounded) after an unexpected exit,
    // preserving the same valid installation and grant.
    fs::write(markers.join("crash-once"), b"1").expect("write crash trigger");
    wait_until(
        "bounded restart after sidecar exit",
        Duration::from_secs(15),
        || json_lines(&markers.join("activated.jsonl")).len() >= 2,
    )
    .await;
    let activated = json_lines(&markers.join("activated.jsonl"));
    assert_ne!(
        activated[0]["activation_id"], activated[1]["activation_id"],
        "{activated:?}"
    );
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    assert_eq!(
        status["plugin_reports"][PLUGIN_ID]["usage"]["calls"],
        json!(2),
        "restart must not double count existing events: {status}"
    );

    // Disabling in the gateway's pipeline revokes the activation; re-enabling
    // starts a fresh activation with a new identity.
    run_cli_json(root, &["plugin", "disable", PLUGIN_ID, "--json"], &[]).await;
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    assert!(
        status
            .get("plugin_reports")
            .is_none_or(|reports| reports.get(PLUGIN_ID).is_none()),
        "{status}"
    );
    run_cli_json(root, &["plugin", "enable", PLUGIN_ID, "--json"], &[]).await;
    wait_until(
        "fresh activation after re-enable",
        Duration::from_secs(15),
        || json_lines(&markers.join("activated.jsonl")).len() >= 3,
    )
    .await;
    let activated = json_lines(&markers.join("activated.jsonl"));
    for pair in activated.windows(2) {
        assert_ne!(
            pair[0]["activation_id"], pair[1]["activation_id"],
            "{activated:?}"
        );
    }
}

#[tokio::test]
async fn gateway_reload_stops_old_report_activation_before_starting_next_generation() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let src = report_plugin_dir(root);
    let markers = root.join("markers");
    fs::create_dir_all(&markers).expect("markers dir");

    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            src.to_str().expect("src path"),
            "--json",
            "--grant",
            "provider.http@1",
            "--grant",
            "host.models.load@1",
            "--grant",
            "host.models.tag@1",
            "--grant",
            "host.usage.report@1",
            "--grant-origin",
            "https://api.example.test",
        ],
        &[],
    )
    .await;
    let values = json!({"marker_dir": markers.to_string_lossy()}).to_string();
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            PLUGIN_ID,
            "--values-json",
            &values,
            "--secrets-json",
            &json!({"token": SECRET_TOKEN}).to_string(),
            "--json",
        ],
        &[],
    )
    .await;

    let addr = free_loopback_addr();
    let mut command = common::tokio_cli(root);
    command
        .args(["start", "--bind", &addr.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let _gateway = common::Gateway(command.spawn().expect("spawn isolated gateway"));
    let deadline = Instant::now() + Duration::from_secs(15);
    while tokio::time::timeout(
        Duration::from_millis(200),
        tokio::net::TcpStream::connect(addr),
    )
    .await
    .map_or(true, |result| result.is_err())
    {
        assert!(Instant::now() < deadline, "gateway did not listen");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    wait_until("initial report activation", Duration::from_secs(20), || {
        json_lines(&markers.join("activated.jsonl")).len() == 1
    })
    .await;
    let first = json_lines(&markers.join("activated.jsonl"));
    let first_pid = first[0]["pid"].as_u64().expect("activation pid");
    let first_activation = first[0]["activation_id"]
        .as_str()
        .expect("activation id")
        .to_owned();

    // Keep one request (the WebSocket handler) holding the old AppState alive.
    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/responses"))
        .await
        .expect("open old-generation websocket");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let config_path = root.join("config.json");
    let mut stored = load_stored_config_from_path(&config_path)
        .expect("load stored config")
        .unwrap_or_default();
    stored.gateway_api_key = Some("reload-report-key".to_owned());
    save_stored_config_to_path(&config_path, &stored).expect("save reload config");

    wait_until(
        "report activation after live reload",
        Duration::from_secs(20),
        || json_lines(&markers.join("activated.jsonl")).len() >= 2,
    )
    .await;
    let activated = json_lines(&markers.join("activated.jsonl"));
    assert_eq!(activated.len(), 2, "{activated:?}");
    let second_pid = activated[1]["pid"]
        .as_u64()
        .expect("reloaded activation pid");
    assert_ne!(
        first_pid, second_pid,
        "old report sidecar must stop before the next generation activates: {activated:?}"
    );
    assert_ne!(
        first_activation,
        activated[1]["activation_id"].as_str().unwrap_or_default(),
        "{activated:?}"
    );
    drop(socket);
}
