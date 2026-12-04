use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{FrameworkModel, engine};
use crate::clients::IntegrationStatus;

const ACCOUNT_ID: &str = "codex-mixin-crommacode";
const RECORD_KIND: &str = "crommacode";
const MODE: &str = "orchestrator";
const DETAIL: &str = "CrommaCode is an agent orchestration client. Codex Mixin is registered as a model provider for Claude Code, Codex, DSH, Pi, and Oh My Pi. Disconnect removes only that provider and preserves other accounts, bindings, and edits.";

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    kind: String,
    store: PathBuf,
    account_id: String,
    original: String,
    applied: String,
    account: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_fingerprint: Option<String>,
}

struct Store {
    original: String,
    value: Value,
}

fn read_text(path: &Path) -> anyhow::Result<Option<String>> {
    engine::validate_path(path)?;
    match std::fs::read_to_string(path) {
        Ok(text) => {
            anyhow::ensure!(
                text.len() <= 1_048_576,
                "CrommaCode provider store is too large to manage safely"
            );
            Ok(Some(text))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn parse_store(path: &Path, original: String) -> anyhow::Result<Store> {
    let value: Value =
        serde_json::from_str(&original).with_context(|| format!("parse {}", path.display()))?;
    let object = value
        .as_object()
        .context("CrommaCode provider store must be an object")?;
    anyhow::ensure!(
        object.get("version").and_then(Value::as_u64) == Some(1),
        "unsupported CrommaCode provider store version"
    );
    anyhow::ensure!(
        object.get("accounts").is_some_and(Value::is_array)
            && object.get("bindings").is_none_or(Value::is_object),
        "invalid CrommaCode provider store"
    );
    Ok(Store { original, value })
}

fn read_store(path: &Path) -> anyhow::Result<Option<Store>> {
    read_text(path)?
        .map(|text| parse_store(path, text))
        .transpose()
}

fn read_key(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    engine::validate_path(path)?;
    match std::fs::read(path) {
        Ok(contents) => {
            anyhow::ensure!(
                contents.len() <= 16_384,
                "CrommaCode account credential is too large to manage safely"
            );
            Ok(Some(contents))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn key_fingerprint(contents: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, contents)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn record(manifest: &Path) -> anyhow::Result<Option<Record>> {
    engine::read_record(manifest)?
        .map(|value| serde_json::from_value(value).context("invalid CrommaCode integration record"))
        .transpose()
}

fn write_record(manifest: &Path, record: &Record) -> anyhow::Result<()> {
    engine::write_record(manifest, &serde_json::to_value(record)?)
}

fn restore_record(manifest: &Path, previous: Option<&Record>) -> anyhow::Result<()> {
    match previous {
        Some(previous) => write_record(manifest, previous),
        None => engine::remove_record(manifest),
    }
}

fn write_store(path: &Path, before: &str, contents: &str) -> anyhow::Result<()> {
    let current = read_text(path)?.context("CrommaCode provider store disappeared")?;
    anyhow::ensure!(
        current == before,
        "CrommaCode provider store changed during the operation; refusing to overwrite it"
    );
    crate::platform::write_owner_only(path, contents.as_bytes())
}

fn encode(value: &Value) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(value)? + "\n")
}

fn account_indexes(store: &Store) -> anyhow::Result<Vec<usize>> {
    let accounts = store
        .value
        .get("accounts")
        .and_then(Value::as_array)
        .context("invalid CrommaCode provider accounts")?;
    let indexes: Vec<_> = accounts
        .iter()
        .enumerate()
        .filter_map(|(index, account)| (account["id"] == ACCOUNT_ID).then_some(index))
        .collect();
    anyhow::ensure!(
        indexes.len() <= 1,
        "multiple Codex Mixin providers exist in CrommaCode; reconcile them first"
    );
    Ok(indexes)
}

fn validate_base(base: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(base).context("gateway URL is invalid")?;
    anyhow::ensure!(
        url.scheme() == "http"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && matches!(url.path(), "" | "/"),
        "CrommaCode requires a plain loopback HTTP gateway URL"
    );
    let host = url.host_str().context("gateway URL has no host")?;
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    anyhow::ensure!(
        loopback,
        "CrommaCode providers without authentication must use a loopback gateway"
    );
    Ok(base.trim_end_matches('/').to_owned())
}

fn runtime(
    gateway_base: &str,
    base: &str,
    protocol: &str,
    request_path: &str,
    models: &[Value],
) -> Value {
    let first = &models[0];
    json!({
        "base_url": base,
        "protocol": protocol,
        "request_path": request_path,
        "models_url": format!("{gateway_base}/v1/models"),
        "models": models,
        "default_model": first["id"],
        "small_model": first["id"],
        "effort": null,
        "max_output": first["max_output"]
    })
}

fn account(base: &str, models: &[FrameworkModel]) -> anyhow::Result<Value> {
    let base = validate_base(base)?;
    anyhow::ensure!(
        !models.is_empty(),
        "no selected models are available for CrommaCode"
    );
    let entries: Vec<_> = models
        .iter()
        .map(|model| {
            anyhow::ensure!(
                !model.id.is_empty() && !model.id.chars().any(char::is_control),
                "invalid model identifier for CrommaCode"
            );
            let context = if model.context_window == 0 {
                128_000
            } else {
                model.context_window
            };
            let output = if model.max_tokens == 0 {
                8_192
            } else {
                model.max_tokens.min(context)
            };
            Ok(json!({
                "id": model.id,
                "name": model.name,
                "context_window": context,
                "max_output": output,
                "efforts": model.efforts,
                "default_effort": model.default_effort,
                "supports_image_input": model.supports_image
            }))
        })
        .collect::<anyhow::Result<_>>()?;
    let v1 = format!("{base}/v1");
    let updated_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_secs();
    Ok(json!({
        "id": ACCOUNT_ID,
        "name": "Codex Mixin",
        "spec_id": null,
        "auth": if cfg!(feature = "client-auth") { "api_key" } else { "none" },
        "runtimes": {
            "claude-code": runtime(&base, &base, "anthropic-messages", "/messages", &entries),
            "codex": runtime(&base, &v1, "openai-responses", "/responses", &entries),
            "dsh": runtime(&base, &v1, "openai-responses", "/responses", &entries),
            "pi": runtime(&base, &v1, "openai-chat", "/chat/completions", &entries),
            "omp": runtime(&base, &v1, "openai-chat", "/chat/completions", &entries)
        },
        "enabled": true,
        "sort_order": 0,
        "updated_at": updated_at,
    }))
}

fn canonical_protocol(protocol: &str) -> &str {
    match protocol {
        "anthropic-messages" => "anthropic",
        "openai-responses" => "openai_responses",
        "openai-chat" => "openai_chat",
        _ => protocol,
    }
}

fn normalized_account(value: &Value) -> Value {
    let mut value = value.clone();
    let Some(account) = value.as_object_mut() else {
        return value;
    };
    account.remove("updated_at");
    let Some(runtimes) = account.get_mut("runtimes").and_then(Value::as_object_mut) else {
        return value;
    };
    for runtime in runtimes.values_mut() {
        let Some(runtime) = runtime.as_object_mut() else {
            continue;
        };
        let Some(protocol) = runtime.get("protocol").and_then(Value::as_str) else {
            continue;
        };
        let normalized = canonical_protocol(protocol);
        if normalized != protocol {
            runtime.insert("protocol".to_owned(), Value::String(normalized.to_owned()));
        }
    }
    value
}

fn same_managed_settings(left: &Value, right: &Value) -> bool {
    normalized_account(left) == normalized_account(right)
}

fn current_account(store: &Store) -> anyhow::Result<Option<&Value>> {
    let indexes = account_indexes(store)?;
    let Some(index) = indexes.first() else {
        return Ok(None);
    };
    Ok(store
        .value
        .get("accounts")
        .and_then(Value::as_array)
        .and_then(|accounts| accounts.get(*index)))
}

enum KeyState {
    NotManaged,
    Missing,
    Matches,
    Different,
}

fn managed_key_state(record: &Record) -> anyhow::Result<KeyState> {
    let Some(expected) = record.key_fingerprint.as_deref() else {
        return Ok(KeyState::NotManaged);
    };
    let path = crate::platform::crommacode_account_key_path(&record.store, ACCOUNT_ID)?;
    Ok(match read_key(&path)? {
        None => KeyState::Missing,
        Some(contents) if key_fingerprint(&contents) == expected => KeyState::Matches,
        Some(_) => KeyState::Different,
    })
}

fn managed_status(store: &Store, record: &Record) -> IntegrationStatus {
    let key_state = managed_key_state(record);
    match current_account(store) {
        Ok(Some(account)) if same_managed_settings(account, &record.account) => {
            let mismatch = if cfg!(feature = "client-auth") && record.key_fingerprint.is_none() {
                Some(
                    "The integration predates authenticated gateway support; disconnect and reconnect it."
                        .to_owned(),
                )
            } else {
                match key_state {
                    Ok(KeyState::NotManaged | KeyState::Matches) => None,
                    Ok(KeyState::Missing) => Some(
                        "The managed Codex Mixin credential is missing from CrommaCode; restore it or disconnect to clear the stale record."
                            .to_owned(),
                    ),
                    Ok(KeyState::Different) => Some(
                        "The managed Codex Mixin credential was edited outside Codex Mixin; restore it or remove it before disconnecting."
                            .to_owned(),
                    ),
                    Err(error) => Some(format!("{error:#}")),
                }
            };
            IntegrationStatus {
                state: if mismatch.is_some() { "drift" } else { "managed" },
                mode: Some(MODE),
                detail: DETAIL,
                error: mismatch,
            }
        }
        Ok(Some(_)) => IntegrationStatus {
            state: "drift",
            mode: Some(MODE),
            detail: DETAIL,
            error: Some(
                "The Codex Mixin provider was edited in CrommaCode; restore or remove it there, then disconnect to clear the stale record."
                    .to_owned(),
            ),
        },
        Ok(None) => IntegrationStatus {
            state: "drift",
            mode: Some(MODE),
            detail: DETAIL,
            error: Some(
                "The managed Codex Mixin provider is missing from CrommaCode; disconnect before reconnecting."
                    .to_owned(),
            ),
        },
        Err(error) => IntegrationStatus {
            state: "error",
            mode: Some(MODE),
            detail: DETAIL,
            error: Some(format!("{error:#}")),
        },
    }
}

pub(super) fn status(manifest: &Path) -> anyhow::Result<IntegrationStatus> {
    let Some(record) = record(manifest)? else {
        return Ok(IntegrationStatus {
            state: "unmanaged",
            mode: Some(MODE),
            detail: DETAIL,
            error: None,
        });
    };
    anyhow::ensure!(
        record.kind == RECORD_KIND && record.account_id == ACCOUNT_ID,
        "invalid CrommaCode integration record"
    );
    let store = read_store(&record.store)?.context("CrommaCode provider store no longer exists")?;
    Ok(managed_status(&store, &record))
}

pub(super) fn install(
    manifest: &Path,
    base: &str,
    key: &str,
    models: &[FrameworkModel],
) -> anyhow::Result<()> {
    let path = crate::platform::crommacode_provider_path()?;
    let key_path = crate::platform::crommacode_account_key_path(&path, ACCOUNT_ID)?;
    let key_contents = if cfg!(feature = "client-auth") {
        anyhow::ensure!(
            !key.trim().is_empty() && key == key.trim() && !key.chars().any(char::is_control),
            "client-auth requires the managed Codex Mixin gateway key"
        );
        Some(key.as_bytes())
    } else {
        None
    };
    let mut expected = account(base, models)?;
    let mut store =
        read_store(&path)?.context("open CrommaCode once before connecting its provider")?;
    let existing_record = record(manifest)?;
    let mut key_to_write = key_contents;
    let mut next_key_fingerprint = key_contents.map(key_fingerprint);
    if let Some(existing) = &existing_record {
        anyhow::ensure!(
            existing.kind == RECORD_KIND
                && existing.account_id == ACCOUNT_ID
                && existing.store == path,
            "CrommaCode binding changed; disconnect the previous integration first"
        );
        expected["updated_at"] = existing.account["updated_at"].clone();
        let Some(current) = current_account(&store)? else {
            anyhow::bail!(
                "the Codex Mixin provider is missing from CrommaCode; disconnect before reconnecting"
            );
        };
        anyhow::ensure!(
            same_managed_settings(current, &existing.account),
            "the Codex Mixin provider was edited in CrommaCode; restore or remove it before reconnecting"
        );
        let key_state = managed_key_state(existing)?;
        match key_state {
            KeyState::NotManaged => {
                anyhow::ensure!(
                    key_to_write.is_none() || read_key(&key_path)?.is_none(),
                    "a CrommaCode credential already exists outside this integration; remove it before reconnecting"
                );
            }
            KeyState::Matches => {
                next_key_fingerprint = existing.key_fingerprint.clone();
                key_to_write = None;
            }
            KeyState::Missing => anyhow::bail!(
                "the managed Codex Mixin credential is missing from CrommaCode; restore it or disconnect before reconnecting"
            ),
            KeyState::Different => anyhow::bail!(
                "the managed Codex Mixin credential was edited outside Codex Mixin; restore it or remove it before reconnecting"
            ),
        }
        if same_managed_settings(current, &expected)
            && existing.key_fingerprint == next_key_fingerprint
        {
            return Ok(());
        }
    }
    let indexes = account_indexes(&store)?;
    if existing_record.is_none() {
        anyhow::ensure!(
            indexes.is_empty(),
            "a Codex Mixin provider already exists without a recovery record; remove it before connecting"
        );
        anyhow::ensure!(
            read_key(&key_path)?.is_none(),
            "a CrommaCode credential already exists without a recovery record; remove it before connecting"
        );
    }
    let accounts = store
        .value
        .get_mut("accounts")
        .and_then(Value::as_array_mut)
        .context("invalid CrommaCode provider accounts")?;
    if let Some(index) = indexes.first() {
        accounts[*index] = expected.clone();
    } else {
        accounts.push(expected.clone());
    }
    let applied = encode(&store.value)?;
    let mut record = Record {
        kind: RECORD_KIND.to_owned(),
        store: path.clone(),
        account_id: ACCOUNT_ID.to_owned(),
        original: store.original.clone(),
        applied: applied.clone(),
        account: expected,
        key_fingerprint: next_key_fingerprint,
    };
    if let Some(existing) = &existing_record {
        record.original = existing.original.clone();
    }
    write_record(manifest, &record)?;
    if let Some(contents) = key_to_write {
        crate::platform::ensure_owner_only_dir(
            key_path
                .parent()
                .context("CrommaCode key path has no parent")?,
        )?;
        if let Err(error) = crate::platform::write_owner_only(&key_path, contents) {
            let cleanup = restore_record(manifest, existing_record.as_ref());
            return Err(match cleanup {
                Ok(()) => error,
                Err(cleanup) => anyhow::anyhow!(
                    "{error:#}; failed to remove the incomplete integration record: {cleanup:#}"
                ),
            });
        }
    }
    if let Err(error) = write_store(&path, &store.original, &record.applied) {
        let key_cleanup = key_to_write.map_or(Ok(()), |_| match std::fs::remove_file(&key_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| format!("remove {}", key_path.display())),
        });
        let record_cleanup = restore_record(manifest, existing_record.as_ref());
        return Err(match (key_cleanup, record_cleanup) {
            (Ok(()), Ok(())) => error,
            (key_cleanup, record_cleanup) => anyhow::anyhow!(
                "{error:#}; cleanup failed: key: {}; record: {}",
                key_cleanup
                    .err()
                    .map(|error| format!("{error:#}"))
                    .unwrap_or_else(|| "ok".to_owned()),
                record_cleanup
                    .err()
                    .map(|error| format!("{error:#}"))
                    .unwrap_or_else(|| "ok".to_owned())
            ),
        });
    }
    Ok(())
}

pub(super) fn remove(manifest: &Path) -> anyhow::Result<()> {
    let Some(record) = record(manifest)? else {
        return Ok(());
    };
    anyhow::ensure!(
        record.kind == RECORD_KIND && record.account_id == ACCOUNT_ID,
        "invalid CrommaCode integration record"
    );
    let key_path = crate::platform::crommacode_account_key_path(&record.store, ACCOUNT_ID)?;
    let key_state = managed_key_state(&record)?;
    anyhow::ensure!(
        !matches!(key_state, KeyState::Different),
        "the managed Codex Mixin credential was edited outside Codex Mixin; refusing to remove it"
    );
    let Some(mut store) = read_store(&record.store)? else {
        remove_managed_key(&key_path, record.key_fingerprint.as_deref())?;
        return engine::remove_record(manifest);
    };
    let indexes = account_indexes(&store)?;
    let Some(index) = indexes.first().copied() else {
        remove_managed_key(&key_path, record.key_fingerprint.as_deref())?;
        return engine::remove_record(manifest);
    };
    let account = store.value["accounts"]
        .as_array()
        .and_then(|accounts| accounts.get(index))
        .context("invalid CrommaCode provider accounts")?;
    anyhow::ensure!(
        same_managed_settings(account, &record.account),
        "the Codex Mixin provider was edited in CrommaCode; refusing to remove it"
    );
    store
        .value
        .get_mut("accounts")
        .and_then(Value::as_array_mut)
        .context("invalid CrommaCode provider accounts")?
        .remove(index);
    let original = parse_store(&record.store, record.original.clone())?;
    let restored = if store.value == original.value {
        record.original.clone()
    } else {
        encode(&store.value)?
    };
    write_store(&record.store, &store.original, &restored)?;
    remove_managed_key(&key_path, record.key_fingerprint.as_deref())?;
    engine::remove_record(manifest)
}

fn remove_managed_key(path: &Path, expected: Option<&str>) -> anyhow::Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let Some(contents) = read_key(path)? else {
        return Ok(());
    };
    anyhow::ensure!(
        key_fingerprint(&contents) == expected,
        "the managed Codex Mixin credential changed during disconnect; refusing to remove it"
    );
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}
