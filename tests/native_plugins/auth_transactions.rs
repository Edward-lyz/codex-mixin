//! Real CLI, Node sidecar and encrypted store coverage for host auth transactions.
use super::*;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

const URL: &str = "http://127.0.0.1:9";
const SECRET_ZERO: &str = r#"{"session":"{\"refresh\":\"r0\",\"generation\":0}"}"#;

fn manifest(id: &str) -> Value {
    json!({
        "schema_version": 2,
        "plugin_api": {"major": 1, "min_minor": 1, "max_minor": 1},
        "id": id,
        "name": "Auth Transaction Fixture",
        "version": "1.0.0",
        "description": "Local host auth transaction fixture",
        "kinds": ["provider", "tools"],
        "runtime": {"kind": "node_stdio", "entry": "main.mjs"},
        "requires": [
            "provider.http@1",
            "auth.refresh@1",
            "ui.action@1",
            "host.auth.lock@1",
            "host.auth.set@1",
            "host.auth.remove@1"
        ],
        "optional": [],
        "capabilities": {"provider": {
            "provider_id": id,
            "display_name": "AuthTx",
            "protocol": "openai_chat",
            "base_url": URL,
            "credential_purpose": "session",
            "supports_quota": true
        }},
        "permissions": {
            "secrets": "own_namespace",
            "upstream_origins": [URL],
            "credentials": {
                "provider.list_models": ["session"],
                "provider.fetch_quota": ["session"],
                "auth.refresh": ["session"],
                "action.run/rotate": ["session"],
                "action.run/purge": ["session"],
                "action.run/look": ["session"]
            }
        },
        "settings_schema": [{"key": "session", "label": "Session", "kind": "secret"}],
        "ui": {"slots": [], "actions": [
            {"id": "rotate", "label": "Rotate", "dangerous": true},
            {"id": "purge", "label": "Purge", "dangerous": true},
            {"id": "look", "label": "Look"}
        ]}
    })
}

fn write(dir: &Path, name: &str, body: &Value) {
    fs::write(dir.join(name), serde_json::to_vec_pretty(body).unwrap()).unwrap();
}

async fn install_fixture(root: &Path, id: &str, action_grants: bool) {
    let dir = root.join("src");
    fs::create_dir_all(&dir).unwrap();
    write(&dir, "mixin-plugin.json", &manifest(id));
    fs::write(dir.join("main.mjs"), FIXTURE).unwrap();
    let path = dir.to_str().unwrap();
    let mut args: Vec<&str> = vec![
        "plugin",
        "install",
        path,
        "--json",
        "--grant",
        "provider.http@1",
        "--grant",
        "auth.refresh@1",
        "--grant",
        "ui.action@1",
        "--grant",
        "host.auth.lock@1",
        "--grant",
        "host.auth.set@1",
        "--grant",
        "host.auth.remove@1",
        "--grant-origin",
        URL,
        "--grant-credential",
        "auth.refresh:session",
        "--grant-credential",
        "provider.list_models:session",
        "--grant-credential",
        "provider.fetch_quota:session",
    ];
    if action_grants {
        args.extend([
            "--grant-credential",
            "action.run/rotate:session",
            "--grant-credential",
            "action.run/purge:session",
            "--grant-credential",
            "action.run/look:session",
        ]);
    }
    let installed = run_cli_json(root, &args, &[]).await;
    assert_eq!(
        installed["activation"]["api"],
        json!({"major": 1, "minor": 1}),
        "{installed}"
    );
}

async fn set_initial_session(root: &Path, id: &str) {
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            id,
            "--secrets-json",
            SECRET_ZERO,
            "--json",
        ],
        &[],
    )
    .await;
}

async fn action(root: &Path, id: &str, name: &str, params: Value, confirm: bool) -> Value {
    let params = params.to_string();
    let mut args = vec![
        "plugin",
        "action",
        "--id",
        id,
        "--action",
        name,
        "--params-json",
        &params,
        "--json",
    ];
    if confirm {
        args.push("--confirm");
    }
    run_cli_json(root, &args, &[]).await
}

async fn rejected(root: &Path, args: &[&str], expected: &str) {
    let out = common::tokio_cli(root)
        .arg("--no-tui")
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains(expected), "{text}");
}

const FIXTURE: &str = r#"
import readline from 'node:readline';
import fs from 'node:fs';
import path from 'node:path';
const pending = new Map();
let next = 1;
const dataDir = process.env.MIXIN_PLUGIN_DATA_DIR;
function send(message) { process.stdout.write(JSON.stringify(message) + '\n'); }
function host(method, params) {
  return new Promise((resolve) => {
    const id = 'p:' + next++;
    pending.set(id, resolve);
    send({ jsonrpc: '2.0', id, method, params });
  });
}
const implemented = {
  implemented_methods: [
    'provider.prepare_request', 'provider.list_models', 'provider.fetch_quota',
    'auth.refresh', 'action.run'
  ],
  implemented_actions: ['rotate', 'purge', 'look']
};
function storedJSON(stored) {
  if (stored && typeof stored === 'object') return stored;
  if (typeof stored === 'string') { try { return JSON.parse(stored); } catch { return {}; } }
  return {};
}
async function transact(callId, source) {
  const locked = await host('host.auth.lock', { call_id: callId });
  if (locked.error) return { locked };
  const leaseId = locked.result.lease_id;
  const stored = storedJSON(locked.result.stored);
  const body = { ...stored, generation: stored.generation + 1, rotated_by: source };
  const written = await host('host.auth.set', { call_id: callId, lease_id: leaseId, body });
  const unlocked = await host('host.auth.unlock', { call_id: callId, lease_id: leaseId });
  return { stored: locked.result.stored, written, unlocked };
}
async function hold(callId) {
  const locked = await host('host.auth.lock', { call_id: callId });
  if (locked.error) return { locked };
  const leaseId = locked.result.lease_id;
  const stored = storedJSON(locked.result.stored);
  fs.mkdirSync(dataDir, { recursive: true });
  fs.writeFileSync(path.join(dataDir, 'locked'), callId);
  const until = Date.now() + 8000;
  while (!fs.existsSync(path.join(dataDir, 'release')) && Date.now() < until) {
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  const body = { ...stored, generation: stored.generation + 1, rotated_by: 'hold' };
  const written = await host('host.auth.set', { call_id: callId, lease_id: leaseId, body });
  const unlocked = await host('host.auth.unlock', { call_id: callId, lease_id: leaseId });
  return { written, unlocked };
}
async function runAction(callId, actionId, input) {
  const mode = (input && input.mode) || 'default';
  if (actionId === 'purge') {
    const locked = await host('host.auth.lock', { call_id: callId });
    if (locked.error) return { locked };
    const leaseId = locked.result.lease_id;
    const removed = await host('host.auth.remove', { call_id: callId, lease_id: leaseId });
    const unlocked = await host('host.auth.unlock', { call_id: callId, lease_id: leaseId });
    return { stored: locked.result.stored, removed, unlocked };
  }
  if (actionId === 'look') {
    const locked = await host('host.auth.lock', { call_id: callId });
    return { locked };
  }
  if (mode === 'hold') return hold(callId);
  if (mode === 'reuse') {
    const locked = await host('host.auth.lock', { call_id: callId });
    if (locked.error) return { locked };
    const leaseId = locked.result.lease_id;
    const unlocked = await host('host.auth.unlock', { call_id: callId, lease_id: leaseId });
    const reused = await host('host.auth.set', { call_id: callId, lease_id: leaseId, body: { generation: 99 } });
    return { unlocked, reused };
  }
  if (mode === 'selector') {
    const rejected = await host('host.auth.lock', { call_id: callId, path: { id: 'other' } });
    const rejectedSet = await host('host.auth.set', { call_id: callId, lease_id: 'forged', body: {} });
    return { rejected, rejectedSet };
  }
  return transact(callId, 'rotate');
}
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  if (!msg.method) {
    const resolve = pending.get(msg.id);
    if (resolve) { pending.delete(msg.id); resolve(msg); }
    return;
  }
  const { id, method, params: p } = msg;
  if (method === 'plugin.handshake') {
    send({ jsonrpc: '2.0', id, result: { api: p.api, accepted: p.offered, ...implemented } });
    return;
  }
  let result, error;
  try {
    if (method === 'provider.list_models') {
      let payload;
      if (p.auth_key) {
        payload = { ...(await transact(p.call_id, 'list_models')), auth_key: p.auth_key, account_ref: p.account_ref };
      } else {
        payload = { auth_key: null };
      }
      fs.mkdirSync(dataDir, { recursive: true });
      fs.writeFileSync(path.join(dataDir, 'models'), JSON.stringify(payload));
      result = { models: [] };
    } else if (method === 'provider.fetch_quota') {
      result = { ok: true };
    } else if (method === 'provider.prepare_request') {
      result = { headers: {} };
    } else if (method === 'action.run') {
      const data = await runAction(p.call_id, p.input.action_id, p.input.input || {});
      result = { ok: true, message: 'auth-tx', data };
    } else {
      error = { code: -32601, message: 'unknown method' };
    }
  } catch (e) {
    error = { code: -32000, message: 'fixture failure: ' + (e && e.message ? e.message : String(e)) };
  }
  send({ jsonrpc: '2.0', id, ...(error ? { error } : { result }) });
});
"#;

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn stored_session(store: &Path, id: &str) -> Value {
    let secrets = codex_mixin::plugin_host::load_plugin_secrets(store, id).unwrap();
    let raw = secrets.get("session").expect("session secret is stored");
    serde_json::from_str(raw).unwrap()
}

#[tokio::test]
async fn host_auth_transactions_rotate_and_remove_through_cli() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let id = "auth-tx";
    install_fixture(root, id, true).await;
    set_initial_session(root, id).await;
    let store = root.join("native-plugins");
    let models = read_json(&root.join("native-plugins/data").join(id).join("models"));
    assert_eq!(models["auth_key"], json!("session"), "{models}");
    assert_eq!(models["stored"], json!({"refresh": "r0", "generation": 0}));
    assert_eq!(models["written"]["result"], json!({"data": true}));
    assert!(models["unlocked"]["result"].is_null());
    assert_eq!(
        stored_session(&store, id),
        json!({"refresh": "r0", "generation": 1, "rotated_by": "list_models"})
    );
    let rotated = action(root, id, "rotate", json!({"mode": "default"}), true).await;
    assert_eq!(rotated["ok"], true, "{rotated}");
    assert_eq!(
        rotated["data"]["stored"],
        json!({"refresh": "r0", "generation": 1, "rotated_by": "list_models"})
    );
    assert_eq!(rotated["data"]["written"]["result"], json!({"data": true}));
    assert!(rotated["data"]["unlocked"]["result"].is_null());
    assert_eq!(
        stored_session(&store, id),
        json!({"refresh": "r0", "generation": 2, "rotated_by": "rotate"})
    );
    let purged = action(root, id, "purge", json!({}), true).await;
    assert_eq!(purged["ok"], true, "{purged}");
    assert_eq!(purged["data"]["removed"]["result"], json!({"data": true}));
    assert!(purged["data"]["unlocked"]["result"].is_null());
    assert!(
        !codex_mixin::plugin_host::load_plugin_secrets(&store, id)
            .unwrap()
            .contains_key("session")
    );
}

#[tokio::test]
async fn host_auth_transactions_reject_concurrent_lock_without_blocking_reader() {
    let temp = tempfile::tempdir().unwrap();
    let root_path = temp.path().to_path_buf();
    let id = "auth-tx";
    install_fixture(&root_path, id, true).await;
    set_initial_session(&root_path, id).await;
    let root = root_path.as_path();
    let data_dir = root.join("native-plugins/data").join(id);
    let holder_root = root_path.clone();
    let holder = tokio::spawn(async move {
        common::tokio_cli(&holder_root)
            .arg("--no-tui")
            .args([
                "plugin",
                "action",
                "--id",
                "auth-tx",
                "--action",
                "rotate",
                "--params-json",
                r#"{"mode":"hold"}"#,
                "--confirm",
                "--json",
            ])
            .output()
            .await
            .unwrap()
    });
    let locked = data_dir.join("locked");
    let wait = tokio::time::timeout(Duration::from_secs(5), async {
        while !locked.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(wait.is_ok(), "holder never announced its lock");
    let contender = action(root, id, "rotate", json!({"mode": "default"}), true).await;
    assert_eq!(contender["ok"], true, "{contender}");
    assert_eq!(
        contender["data"]["locked"]["error"]["data"]["code"],
        json!("conflict")
    );
    assert_eq!(
        contender["data"]["locked"]["error"]["data"]["retryable"],
        json!(true)
    );
    fs::write(data_dir.join("release"), b"go").unwrap();
    let out = holder.await.unwrap();
    assert!(out.status.success(), "{out:?}");
    let held: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(held["ok"], true, "{held}");
    assert_eq!(held["data"]["written"]["result"], json!({"data": true}));
    assert!(held["data"]["unlocked"]["result"].is_null());
    assert_eq!(
        stored_session(&root_path.join("native-plugins"), id),
        json!({"refresh": "r0", "generation": 2, "rotated_by": "hold"})
    );
}

#[tokio::test]
async fn host_auth_transactions_reject_unauthorized_selectors_and_expired_leases() {
    let first = tempfile::tempdir().unwrap();
    let root = first.path();
    let id = "auth-tx";
    install_fixture(root, id, false).await;
    set_initial_session(root, id).await;
    let looked = action(root, id, "look", json!({}), false).await;
    assert_eq!(looked["ok"], true, "{looked}");
    assert_eq!(
        looked["data"]["locked"]["error"]["data"]["code"],
        json!("permission_denied")
    );
    let missing = action(root, id, "rotate", json!({}), true).await;
    assert_eq!(missing["ok"], true, "{missing}");
    assert_eq!(
        missing["data"]["locked"]["error"]["data"]["code"],
        json!("permission_denied")
    );
    rejected(
        root,
        &[
            "plugin", "action", "--id", id, "--action", "rotate", "--json",
        ],
        "dangerous operation requires --confirm",
    )
    .await;
    assert_eq!(
        stored_session(&root.join("native-plugins"), id),
        json!({"refresh": "r0", "generation": 1, "rotated_by": "list_models"})
    );
    let second = tempfile::tempdir().unwrap();
    let root = second.path();
    install_fixture(root, id, true).await;
    set_initial_session(root, id).await;
    let reused = action(root, id, "rotate", json!({"mode": "reuse"}), true).await;
    assert_eq!(reused["ok"], true, "{reused}");
    assert!(reused["data"]["unlocked"]["result"].is_null());
    assert_eq!(
        reused["data"]["reused"]["error"]["data"]["code"],
        json!("call_expired")
    );
    let selector = action(root, id, "rotate", json!({"mode": "selector"}), true).await;
    assert_eq!(selector["ok"], true, "{selector}");
    assert_eq!(
        selector["data"]["rejected"]["error"]["data"]["code"],
        json!("invalid_input")
    );
    assert_eq!(
        selector["data"]["rejectedSet"]["error"]["data"]["code"],
        json!("call_expired")
    );
}

#[tokio::test]
async fn credential_commit_gate_linearizes_cancellation_before_write() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let id = "auth-tx";
    install_fixture(&root, id, true).await;
    set_initial_session(&root, id).await;

    let outcome = tokio::task::spawn_blocking(move || {
        let store = root.join("native-plugins");
        let plugin = codex_mixin::plugin_host::load_plugin(&store, id).unwrap();
        let snapshot =
            codex_mixin::plugin_host::store::credential_snapshot(&store, id, "session").unwrap();
        let gate = Arc::new(Mutex::new(()));
        let live = Arc::new(AtomicBool::new(true));
        let cancel_started = Arc::new(AtomicBool::new(false));
        let cancel_attempting = Arc::new(AtomicBool::new(false));
        let cancel_done = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));

        let active = {
            let live = Arc::clone(&live);
            let cancel_started = Arc::clone(&cancel_started);
            let cancel_attempting = Arc::clone(&cancel_attempting);
            let cancel_done = Arc::clone(&cancel_done);
            let wake = Arc::clone(&wake);
            move || {
                let (lock, ready) = &*wake;
                let mut guard = lock.lock().unwrap();
                // The active closure runs while the commit gate is held.
                // Let cancellation start only now, then wait until it is
                // actually trying to flip liveness.
                cancel_started.store(true, Ordering::Release);
                ready.notify_all();
                while !cancel_attempting.load(Ordering::Acquire) {
                    guard = ready.wait(guard).unwrap();
                }
                // A cancellation that does not share the commit gate would set
                // `live` false before this deadline. Sharing it keeps the cancel
                // blocked until the commit has finished writing.
                let deadline = Instant::now() + Duration::from_millis(200);
                while !cancel_done.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (next, _) = ready.wait_timeout(guard, deadline - now).unwrap();
                    guard = next;
                }
                drop(guard);
                live.load(Ordering::Acquire)
            }
        };
        let cancel = {
            let gate = Arc::clone(&gate);
            let live = Arc::clone(&live);
            let cancel_started = Arc::clone(&cancel_started);
            let cancel_attempting = Arc::clone(&cancel_attempting);
            let cancel_done = Arc::clone(&cancel_done);
            let wake = Arc::clone(&wake);
            std::thread::spawn(move || {
                let (lock, ready) = &*wake;
                {
                    let mut guard = lock.lock().unwrap();
                    while !cancel_started.load(Ordering::Acquire) {
                        guard = ready.wait(guard).unwrap();
                    }
                    cancel_attempting.store(true, Ordering::Release);
                    ready.notify_all();
                }
                let _commit = gate.lock().unwrap();
                live.store(false, Ordering::Release);
                let _guard = lock.lock().unwrap();
                cancel_done.store(true, Ordering::Release);
                ready.notify_all();
            })
        };
        let result = codex_mixin::plugin_host::store::replace_credential(
            &store,
            &plugin,
            "session",
            "action.run/rotate",
            &snapshot,
            json!({"refresh": "r2", "generation": 2}).to_string(),
            codex_mixin::plugin_host::store::CredentialCommit {
                active,
                gate: &gate,
            },
        );
        cancel.join().unwrap();
        (result.map(|_| ()), live.load(Ordering::Acquire), store)
    })
    .await
    .unwrap();

    let stored = stored_session(&outcome.2, id);
    assert!(
        outcome.0.is_ok(),
        "commit that won the gate must finish before cancellation: {:?}, {stored}",
        outcome.0.err().map(|error| format!("{error:#}"))
    );
    assert!(!outcome.1, "cancellation must still run after commit");
    assert_eq!(stored, json!({"refresh": "r2", "generation": 2}));
}

#[tokio::test]
async fn credential_commit_gate_is_free_while_waiting_for_secret_lock() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let id = "auth-tx";
    install_fixture(&root, id, true).await;
    set_initial_session(&root, id).await;
    let before = stored_session(&root.join("native-plugins"), id);

    let outcome = tokio::task::spawn_blocking(move || {
        use fs2::FileExt;

        let store = root.join("native-plugins");
        let plugin = codex_mixin::plugin_host::load_plugin(&store, id).unwrap();
        let snapshot =
            codex_mixin::plugin_host::store::credential_snapshot(&store, id, "session").unwrap();
        let secret_lock = codex_mixin::platform::oauth::lock_oauth(
            &store.join("secrets").join(format!("{id}.json")),
        )
        .unwrap();
        let gate = Arc::new(Mutex::new(()));
        let live = Arc::new(AtomicBool::new(true));
        let commit_store = store.clone();
        let commit = {
            let gate = Arc::clone(&gate);
            let live = Arc::clone(&live);
            std::thread::spawn(move || {
                codex_mixin::plugin_host::store::replace_credential(
                    &commit_store,
                    &plugin,
                    "session",
                    "action.run/rotate",
                    &snapshot,
                    json!({"refresh": "r3", "generation": 3}).to_string(),
                    codex_mixin::plugin_host::store::CredentialCommit {
                        active: || live.load(Ordering::Acquire),
                        gate: &gate,
                    },
                )
            })
        };
        // Once the state lock is held, replace_credential is waiting for the
        // secret lock held above. Cancellation must still be able to take the
        // commit gate during that wait.
        let state_lock_path = store.join("state.lock");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&state_lock_path)
                .unwrap();
            match file.try_lock_exclusive() {
                Ok(()) => {
                    FileExt::unlock(&file).unwrap();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("unexpected state lock probe error: {error}"),
            }
            assert!(
                Instant::now() < deadline,
                "replace_credential never reached the held secret lock"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let _commit = gate
            .try_lock()
            .expect("commit gate must not cover file lock waits");
        live.store(false, Ordering::Release);
        drop(_commit);
        drop(secret_lock);
        let result = commit.join().unwrap();
        (result.map(|_| ()), store)
    })
    .await
    .unwrap();

    assert!(
        outcome.0.is_err(),
        "cancellation before the final liveness check must abort the write"
    );
    assert_eq!(stored_session(&outcome.1, id), before);
}
