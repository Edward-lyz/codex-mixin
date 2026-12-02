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

#[derive(Serialize, Deserialize)]
struct Record {
    kind: String,
    store: PathBuf,
    account_id: String,
    original: String,
    applied: String,
    account: Value,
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

fn record(manifest: &Path) -> anyhow::Result<Option<Record>> {
    engine::read_record(manifest)?
        .map(|value| serde_json::from_value(value).context("invalid CrommaCode integration record"))
        .transpose()
}

fn write_record(manifest: &Path, record: &Record) -> anyhow::Result<()> {
    engine::write_record(manifest, &serde_json::to_value(record)?)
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
        "auth": "none",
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

fn same_managed_settings(left: &Value, right: &Value) -> bool {
    let mut left = left.clone();
    let mut right = right.clone();
    if let Some(left) = left.as_object_mut() {
        left.remove("updated_at");
    }
    if let Some(right) = right.as_object_mut() {
        right.remove("updated_at");
    }
    left == right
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

fn managed_status(store: &Store, expected: &Value) -> IntegrationStatus {
    match current_account(store) {
        Ok(Some(account)) if account == expected => IntegrationStatus {
            state: "managed",
            mode: Some(MODE),
            detail: DETAIL,
            error: None,
        },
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
    Ok(managed_status(&store, &record.account))
}

pub(super) fn install(
    manifest: &Path,
    base: &str,
    _key: &str,
    models: &[FrameworkModel],
) -> anyhow::Result<()> {
    let path = crate::platform::crommacode_provider_path()?;
    let mut expected = account(base, models)?;
    let mut store =
        read_store(&path)?.context("open CrommaCode once before connecting its provider")?;
    let existing_record = record(manifest)?;
    if let Some(existing) = &existing_record {
        anyhow::ensure!(
            existing.kind == RECORD_KIND
                && existing.account_id == ACCOUNT_ID
                && existing.store == path,
            "CrommaCode binding changed; disconnect the previous integration first"
        );
        anyhow::ensure!(
            same_managed_settings(&existing.account, &expected),
            "CrommaCode settings changed; disconnect before reconnecting"
        );
        expected["updated_at"] = existing.account["updated_at"].clone();
        if current_account(&store)?.is_some_and(|account| account == &existing.account) {
            return Ok(());
        }
    }
    let indexes = account_indexes(&store)?;
    if existing_record.is_none() {
        anyhow::ensure!(
            indexes.is_empty(),
            "a Codex Mixin provider already exists without a recovery record; remove it before connecting"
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
    };
    if let Some(existing) = existing_record {
        record.original = existing.original;
    }
    write_record(manifest, &record)?;
    write_store(&path, &store.original, &record.applied)
}

pub(super) fn remove(manifest: &Path) -> anyhow::Result<()> {
    let Some(record) = record(manifest)? else {
        return Ok(());
    };
    anyhow::ensure!(
        record.kind == RECORD_KIND && record.account_id == ACCOUNT_ID,
        "invalid CrommaCode integration record"
    );
    let Some(mut store) = read_store(&record.store)? else {
        return engine::remove_record(manifest);
    };
    let indexes = account_indexes(&store)?;
    let Some(index) = indexes.first().copied() else {
        return engine::remove_record(manifest);
    };
    let account = store.value["accounts"]
        .as_array()
        .and_then(|accounts| accounts.get(index))
        .context("invalid CrommaCode provider accounts")?;
    anyhow::ensure!(
        account == &record.account,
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
    engine::remove_record(manifest)
}
