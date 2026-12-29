//! A durable undo journal written before any configuration mutation.
//! Callers serialize operations and select journals from their private state.
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::ErrorReason;
use crate::platform::{ensure_owner_only_dir, write_owner_only};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) enum Format {
    Json,
    Yaml,
    Toml,
    Env,
    Text,
}

pub(super) struct Patch {
    pub path: PathBuf,
    pub format: Format,
    pub fields: Vec<(Vec<String>, Value)>,
    pub remove_fields: Vec<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
struct Field {
    path: Vec<String>,
    before: Option<Value>,
    after: Value,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    removed: bool,
}

impl Field {
    fn applied_value(&self) -> Option<&Value> {
        (!self.removed).then_some(&self.after)
    }
}
#[derive(Serialize, Deserialize)]
struct Entry {
    path: PathBuf,
    format: Format,
    original: Option<String>,
    applied: String,
    fields: Vec<Field>,
}
#[derive(Serialize, Deserialize)]
struct Journal {
    entries: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    refresh: Vec<RefreshEntry>,
}

#[derive(Serialize, Deserialize)]
struct RefreshEntry {
    before: String,
    entry: Entry,
}

pub(super) fn validate_path(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        path.is_absolute(),
        "configuration path must be absolute: {}",
        path.display()
    );
    for component in path.components() {
        anyhow::ensure!(
            !matches!(component, Component::ParentDir | Component::CurDir),
            "configuration path must be normalized"
        );
    }
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => anyhow::ensure!(
                !meta.file_type().is_symlink(),
                "refusing symbolic link: {}",
                ancestor.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", ancestor.display()));
            }
        }
    }
    Ok(())
}

fn read(path: &Path) -> anyhow::Result<Option<String>> {
    validate_path(path)?;
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

pub(super) fn read_record(path: &Path) -> anyhow::Result<Option<Value>> {
    read(path)?
        .map(|text| {
            anyhow::ensure!(
                text.len() <= 1_048_576,
                "native integration record is too large"
            );
            serde_json::from_str(&text).context("invalid native integration record")
        })
        .transpose()
}

pub(super) fn write_record(path: &Path, value: &Value) -> anyhow::Result<()> {
    validate_path(path)?;
    ensure_owner_only_dir(path.parent().context("native record has no parent")?)?;
    let bytes = serde_json::to_vec(value)?;
    anyhow::ensure!(
        bytes.len() <= 1_048_576,
        "native integration record is too large"
    );
    write_owner_only(path, &bytes)
}

pub(super) fn remove_record(path: &Path) -> anyhow::Result<()> {
    validate_path(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("remove native integration record"),
    }
}

// JSONC is normalized on write; exact original bytes are restored when possible.
pub(super) fn parse_jsonc(text: &str) -> anyhow::Result<Value> {
    let mut bytes = text.as_bytes().to_vec();
    let mut index = 0;
    let mut quoted = false;
    while index < bytes.len() {
        if quoted {
            match bytes[index] {
                b'\\' => index += 1,
                b'"' => quoted = false,
                _ => {}
            }
        } else if bytes[index] == b'"' {
            quoted = true;
        } else if bytes.get(index..index + 2) == Some(b"//") {
            while index < bytes.len() && bytes[index] != b'\n' {
                bytes[index] = b' ';
                index += 1;
            }
            continue;
        } else if bytes.get(index..index + 2) == Some(b"/*") {
            bytes[index] = b' ';
            bytes[index + 1] = b' ';
            index += 2;
            loop {
                anyhow::ensure!(index + 1 < bytes.len(), "unterminated JSONC comment");
                if &bytes[index..index + 2] == b"*/" {
                    bytes[index] = b' ';
                    bytes[index + 1] = b' ';
                    index += 2;
                    break;
                }
                if bytes[index] != b'\n' {
                    bytes[index] = b' ';
                }
                index += 1;
            }
            continue;
        }
        index += 1;
    }
    index = 0;
    quoted = false;
    while index < bytes.len() {
        if quoted {
            match bytes[index] {
                b'\\' => index += 1,
                b'"' => quoted = false,
                _ => {}
            }
        } else if bytes[index] == b'"' {
            quoted = true;
        } else if bytes[index] == b',' {
            let next = bytes[index + 1..].iter().find(|b| !b.is_ascii_whitespace());
            if matches!(next, Some(b']' | b'}')) {
                bytes[index] = b' ';
            }
        }
        index += 1;
    }
    serde_json::from_slice(&bytes).context("parse JSON/JSONC configuration")
}

fn parse(text: Option<&str>, format: Format) -> anyhow::Result<Value> {
    let Some(text) = text else {
        return Ok(json!({}));
    };
    match format {
        Format::Env => super::dotenv::parse(text),
        Format::Text => Ok(json!(text)),
        Format::Json => parse_jsonc(text),
        Format::Yaml => serde_yaml::from_str(text).context("parse YAML configuration"),
        Format::Toml => {
            let document = text
                .parse::<toml_edit::DocumentMut>()
                .context("parse TOML configuration")?;
            toml_item(&toml_edit::Item::Table(document.as_table().clone()))
        }
    }
}

fn encode(value: &Value, format: Format) -> anyhow::Result<String> {
    Ok(match format {
        Format::Env => super::dotenv::encode(value)?,
        Format::Text => value
            .as_str()
            .context("managed text file must be UTF-8 text")?
            .to_owned(),
        Format::Json => serde_json::to_string_pretty(value)? + "\n",
        Format::Yaml => serde_yaml::to_string(value)?,
        Format::Toml => {
            let mut document = toml_edit::DocumentMut::new();
            for (key, value) in value
                .as_object()
                .context("TOML document root must be an object")?
            {
                document[key] = toml_edit::Item::Value(json_to_toml(value)?);
            }
            document.to_string()
        }
    })
}

fn toml_item(item: &toml_edit::Item) -> anyhow::Result<Value> {
    match item {
        toml_edit::Item::None => Ok(Value::Null),
        toml_edit::Item::Value(value) => toml_to_json(value),
        toml_edit::Item::Table(table) => Ok(Value::Object(
            table
                .iter()
                .map(|(k, v)| Ok((k.to_owned(), toml_item(v)?)))
                .collect::<anyhow::Result<_>>()?,
        )),
        toml_edit::Item::ArrayOfTables(tables) => Ok(Value::Array(
            tables
                .iter()
                .map(|t| toml_item(&toml_edit::Item::Table(t.clone())))
                .collect::<anyhow::Result<_>>()?,
        )),
    }
}

fn toml_to_json(value: &toml_edit::Value) -> anyhow::Result<Value> {
    Ok(match value {
        toml_edit::Value::String(v) => json!(v.value()),
        toml_edit::Value::Integer(v) => json!(v.value()),
        toml_edit::Value::Float(v) => {
            anyhow::ensure!(
                v.value().is_finite(),
                "non-finite TOML float cannot be managed"
            );
            json!(v.value())
        }
        toml_edit::Value::Boolean(v) => json!(v.value()),
        toml_edit::Value::Datetime(_) => {
            anyhow::bail!("TOML datetime configuration requires a dedicated adapter")
        }
        toml_edit::Value::Array(a) => json!(
            a.iter()
                .map(toml_to_json)
                .collect::<anyhow::Result<Vec<_>>>()?
        ),
        toml_edit::Value::InlineTable(t) => Value::Object(
            t.iter()
                .map(|(k, v)| Ok((k.to_owned(), toml_to_json(v)?)))
                .collect::<anyhow::Result<_>>()?,
        ),
    })
}

fn json_to_toml(value: &Value) -> anyhow::Result<toml_edit::Value> {
    Ok(match value {
        Value::String(v) => toml_edit::Value::from(v.as_str()),
        Value::Bool(v) => toml_edit::Value::from(*v),
        Value::Number(v) => {
            if let Some(integer) = v.as_i64() {
                toml_edit::Value::from(integer)
            } else {
                toml_edit::Value::from(v.as_f64().context("invalid TOML number")?)
            }
        }
        Value::Array(values) => {
            let mut array = toml_edit::Array::new();
            for value in values {
                array.push(json_to_toml(value)?);
            }
            toml_edit::Value::Array(array)
        }
        Value::Object(values) => {
            let mut table = toml_edit::InlineTable::new();
            for (key, value) in values {
                table.insert(key, json_to_toml(value)?);
            }
            toml_edit::Value::InlineTable(table)
        }
        Value::Null => anyhow::bail!("TOML cannot represent null"),
    })
}

fn get<'a>(value: &'a Value, path: &[String]) -> Option<&'a Value> {
    let mut cursor = value;
    for key in path {
        cursor = cursor.get(key)?;
    }
    Some(cursor)
}

fn set(value: &mut Value, path: &[String], replacement: Option<Value>) -> anyhow::Result<()> {
    let Some((key, rest)) = path.split_first() else {
        *value = replacement.context("cannot delete document root")?;
        return Ok(());
    };
    let object = value
        .as_object_mut()
        .context("configuration parent must be an object")?;
    if rest.is_empty() {
        if let Some(replacement) = replacement {
            object.insert(key.clone(), replacement);
        } else {
            object.remove(key);
        }
        return Ok(());
    }
    if replacement.is_none() && !object.contains_key(key) {
        return Ok(());
    }
    let child = object.entry(key.clone()).or_insert_with(|| json!({}));
    set(child, rest, replacement)?;
    if child.as_object().is_some_and(serde_json::Map::is_empty) {
        object.remove(key);
    }
    Ok(())
}

pub(super) fn entry_paths(manifest: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let Some(text) = read(manifest)? else {
        return Ok(Vec::new());
    };
    let journal: Journal = serde_json::from_str(&text).context("parse framework undo journal")?;
    anyhow::ensure!(
        journal.refresh.iter().all(|pending| journal
            .entries
            .iter()
            .any(|entry| entry.path == pending.entry.path)),
        "unknown target in pending journal refresh"
    );
    Ok(journal
        .entries
        .into_iter()
        .map(|entry| entry.path)
        .collect())
}

pub(super) fn read_config(path: &Path, format: Format) -> anyhow::Result<Value> {
    parse(read(path)?.as_deref(), format).with_context(|| format!("parse {}", path.display()))
}

pub(super) fn apply(manifest: &Path, patches: Vec<Patch>) -> anyhow::Result<()> {
    if read(manifest)?.is_some() {
        anyhow::ensure!(
            is_managed(manifest)?,
            "integration was interrupted; disconnect before retrying"
        );
        return Ok(());
    }
    let mut entries: Vec<Entry> = Vec::new();
    for patch in patches {
        anyhow::ensure!(
            patch.path != manifest && !entries.iter().any(|e| e.path == patch.path),
            "duplicate transaction path"
        );
        let original = read(&patch.path)?;
        let mut value = parse(original.as_deref(), patch.format)?;
        let mut fields: Vec<Field> = Vec::new();
        for (path, after) in patch
            .fields
            .into_iter()
            .map(|(path, value)| (path, Some(value)))
            .chain(patch.remove_fields.into_iter().map(|path| (path, None)))
        {
            anyhow::ensure!(
                !fields
                    .iter()
                    .any(|f| f.path.starts_with(&path) || path.starts_with(&f.path)),
                "overlapping configuration fields"
            );
            let before = get(&value, &path).cloned();
            // Provider namespaces are owned only after a journal is created.
            if path.iter().any(|s| s.starts_with("codex-mixin")) {
                anyhow::ensure!(
                    before.is_none(),
                    "codex-mixin configuration already exists without an undo journal"
                );
            }
            fields.push(Field {
                path: path.clone(),
                before,
                after: after.clone().unwrap_or(Value::Null),
                removed: after.is_none(),
            });
            set(&mut value, &path, after)?;
        }
        entries.push(Entry {
            path: patch.path,
            format: patch.format,
            original,
            applied: encode(&value, patch.format)?,
            fields,
        });
    }
    ensure_owner_only_dir(manifest.parent().context("undo journal has no parent")?)?;
    write_owner_only(
        manifest,
        &serde_json::to_vec(&Journal {
            entries,
            refresh: Vec::new(),
        })?,
    )?;
    let journal: Journal = serde_json::from_str(&read(manifest)?.context("undo journal missing")?)?;
    for entry in &journal.entries {
        // Leave the journal on error so Disconnect can recover completed writes.
        write_owner_only(&entry.path, entry.applied.as_bytes())?;
    }
    Ok(())
}

fn complete_refresh(manifest: &Path, journal: &mut Journal) -> anyhow::Result<()> {
    for pending in &journal.refresh {
        let current = read(&pending.entry.path)?
            .context("agent config disappeared during catalog refresh")?;
        anyhow::ensure!(
            current == pending.before || current == pending.entry.applied,
            ErrorReason::ChangedElsewhere.error("agent config changed during catalog refresh")
        );
    }
    for pending in journal.refresh.drain(..) {
        if read(&pending.entry.path)?.as_deref() != Some(pending.entry.applied.as_str()) {
            write_owner_only(&pending.entry.path, pending.entry.applied.as_bytes())?;
        }
        let entry = journal
            .entries
            .iter_mut()
            .find(|entry| entry.path == pending.entry.path)
            .context("agent refresh target is not managed")?;
        *entry = pending.entry;
    }
    write_owner_only(manifest, &serde_json::to_vec(journal)?)
}

pub(super) fn finish_pending_refresh(manifest: &Path) -> anyhow::Result<()> {
    if let Some(text) = read(manifest)? {
        let mut journal: Journal =
            serde_json::from_str(&text).context("parse framework undo journal")?;
        if !journal.refresh.is_empty() {
            complete_refresh(manifest, &mut journal)?;
        }
    }
    Ok(())
}

/// Re-render only existing, journal-owned fields. A pending generation is
/// persisted before writing any of its files so a retry can finish the batch.
pub(super) fn refresh(
    manifest: &Path,
    patches: Vec<Patch>,
    free: &[&[&str]],
) -> anyhow::Result<()> {
    finish_pending_refresh(manifest)?;
    let mut journal: Journal =
        serde_json::from_str(&read(manifest)?.context("agent journal is missing")?)?;
    anyhow::ensure!(
        patches.len() == journal.entries.len(),
        "agent refresh changed which files are managed"
    );
    let mut seen = std::collections::BTreeSet::new();
    for patch in patches {
        anyhow::ensure!(
            seen.insert(patch.path.clone()),
            "duplicate agent refresh target"
        );
        let entry = journal
            .entries
            .iter()
            .find(|entry| entry.path == patch.path)
            .context("unknown agent refresh target")?;
        anyhow::ensure!(
            std::mem::discriminant(&entry.format) == std::mem::discriminant(&patch.format),
            "agent refresh changed a config format"
        );
        let before = read(&entry.path)?.context("managed agent config is missing")?;
        let mut current = parse(Some(&before), entry.format)?;
        let mut replacements = patch
            .fields
            .into_iter()
            .map(|(path, value)| (path, Some(value)))
            .chain(patch.remove_fields.into_iter().map(|path| (path, None)))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut fields = Vec::with_capacity(entry.fields.len());
        for field in &entry.fields {
            let value = replacements
                .remove(&field.path)
                .context("agent refresh changed which fields are managed")?;
            let actual = get(&current, &field.path).cloned();
            let editable = is_free(field, actual.as_ref(), free);
            anyhow::ensure!(
                actual.as_ref() == field.applied_value() || editable,
                "agent managed field changed before refresh"
            );
            let replacement = if editable { actual } else { value };
            set(&mut current, &field.path, replacement.clone())?;
            fields.push(Field {
                path: field.path.clone(),
                before: field.before.clone(),
                removed: replacement.is_none(),
                after: replacement.unwrap_or(Value::Null),
            });
        }
        anyhow::ensure!(
            replacements.is_empty(),
            "agent refresh added unmanaged fields"
        );
        let applied = encode(&current, entry.format)?;
        // Leave the old journal alone when serialization and fields are unchanged.
        if applied != before {
            journal.refresh.push(RefreshEntry {
                before,
                entry: Entry {
                    path: entry.path.clone(),
                    format: entry.format,
                    original: entry.original.clone(),
                    applied,
                    fields,
                },
            });
        }
    }
    if journal.refresh.is_empty() {
        return Ok(());
    }
    write_owner_only(manifest, &serde_json::to_vec(&journal)?)?;
    complete_refresh(manifest, &mut journal)
}

/// Fields changed during normal use do not invalidate the undo journal.
fn is_free(field: &Field, current: Option<&Value>, free: &[&[&str]]) -> bool {
    free.iter().any(|path| {
        if field
            .path
            .iter()
            .map(String::as_str)
            .eq(path.iter().copied())
        {
            return true;
        }
        // A journal can own an object whose individual child is editable.
        // Match the declared parent path before comparing the other children.
        if let Some((&child, parent)) = path.split_last()
            && parent.len() == field.path.len()
            && parent.contains(&"*")
            && parent
                .iter()
                .zip(&field.path)
                .all(|(&segment, actual)| segment == "*" || segment == actual)
            && let Some(mut current) = current.and_then(Value::as_object).cloned()
            && let Some(mut applied) = field.applied_value().and_then(Value::as_object).cloned()
        {
            current.remove(child);
            applied.remove(child);
            return current == applied;
        }
        false
    })
}

fn names_mixin_model(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|model| model.strip_prefix(super::PROVIDER))
        .is_some_and(|rest| rest.starts_with('/'))
}

fn is_mixin_owned(field: &Field) -> bool {
    field
        .path
        .iter()
        .any(|segment| segment.starts_with(super::PROVIDER))
}

enum RestoreAction {
    Skip,
    Remove,
    Write(String),
}

pub(super) fn is_managed(manifest: &Path) -> anyhow::Result<bool> {
    is_managed_except(manifest, &[])
}

/// Update an editable field already owned by the active journal. The original
/// journal remains able to restore the native configuration after selection.
pub(super) fn set_free_fields(
    manifest: &Path,
    target: &Path,
    fields: Vec<(&[String], Value)>,
) -> anyhow::Result<()> {
    let journal: Journal =
        serde_json::from_str(&read(manifest)?.context("agent journal is missing")?)?;
    let entry = journal
        .entries
        .iter()
        .find(|entry| entry.path == target)
        .context("model file is not owned by the agent journal")?;
    let mut config = read_config(target, entry.format)?;
    for (path, value) in fields {
        anyhow::ensure!(
            entry
                .fields
                .iter()
                .any(|field| field.path == path && !field.removed),
            "selected field is not owned by the agent journal"
        );
        set(&mut config, path, Some(value))?;
    }
    write_owner_only(target, encode(&config, entry.format)?.as_bytes())
}

pub(super) fn set_config_field(
    target: &Path,
    format: Format,
    path: &[String],
    value: Value,
) -> anyhow::Result<()> {
    let mut config = read_config(target, format)?;
    set(&mut config, path, Some(value))?;
    write_owner_only(target, encode(&config, format)?.as_bytes())
}

pub(super) fn is_managed_except(manifest: &Path, free: &[&[&str]]) -> anyhow::Result<bool> {
    let Some(text) = read(manifest)? else {
        return Ok(false);
    };
    let journal: Journal = serde_json::from_str(&text).context("parse framework undo journal")?;
    if !journal.entries.iter().any(|entry| !entry.fields.is_empty()) {
        return Ok(false);
    }
    for entry in journal.entries {
        let value = read_config(&entry.path, entry.format)?;
        anyhow::ensure!(
            entry.fields.iter().all(|field| {
                let current = get(&value, &field.path);
                current == field.applied_value() || is_free(field, current, free)
            }),
            "managed fields changed or installation was interrupted at {}; disconnect to inspect recovery",
            entry.path.display()
        );
    }
    Ok(true)
}

pub(super) fn remove(manifest: &Path) -> anyhow::Result<()> {
    remove_except(manifest, &[])
}

/// Read-only dry run of [`remove_except`], so callers can order other
/// cleanup after the point where a conflict would be reported.
pub(super) fn verify_removable(manifest: &Path, free: &[&[&str]]) -> anyhow::Result<()> {
    let Some(text) = read(manifest)? else {
        return Ok(());
    };
    let journal: Journal = serde_json::from_str(&text).context("parse framework undo journal")?;
    plan_removal(&journal, free).map(drop)
}

fn plan_entry_removal(entry: &Entry, free: &[&[&str]]) -> anyhow::Result<RestoreAction> {
    let Some(current) = read(&entry.path)? else {
        // The target file is already gone (for example, the agent was uninstalled);
        // skip it instead of scheduling a deletion that could race with a new save.
        return Ok(RestoreAction::Skip);
    };
    if entry.original.as_deref() == Some(current.as_str()) {
        return Ok(RestoreAction::Skip);
    }
    if current == entry.applied {
        return Ok(match &entry.original {
            Some(text) => RestoreAction::Write(text.clone()),
            None => RestoreAction::Remove,
        });
    }
    let mut value = parse(Some(&current), entry.format)?;
    // The saved document distinguishes absent fields from explicit nulls
    // even for journals that serialized both as `"before": null`.
    let original = parse(entry.original.as_deref(), entry.format)?;
    let all_non_free_applied = entry
        .fields
        .iter()
        .filter(|field| !is_free(field, get(&value, &field.path), free))
        .all(|field| get(&value, &field.path) == field.applied_value());
    let all_non_free_original = !all_non_free_applied
        && entry
            .fields
            .iter()
            .filter(|field| !is_free(field, get(&value, &field.path), free))
            .all(|field| get(&value, &field.path) == get(&original, &field.path));
    for field in &entry.fields {
        let actual = get(&value, &field.path);
        let free_allowed = is_free(field, actual, free)
            && (is_mixin_owned(field) || all_non_free_applied || all_non_free_original);
        anyhow::ensure!(
            actual == field.applied_value()
                || actual == get(&original, &field.path)
                || free_allowed,
            "refusing to overwrite edited managed field in {}",
            entry.path.display()
        );
    }
    for field in &entry.fields {
        let actual = get(&value, &field.path);
        let free_field = is_free(field, actual, free);
        // Preserve shared free fields (such as FreeHand's model/context_window)
        // when every non-free managed field has already returned to its original
        // state, so switching back to a user connection keeps its edits.
        if free_field && !is_mixin_owned(field) && all_non_free_original {
            continue;
        }
        // agy writes a `codex-mixin/` alias and allows native models while
        // connected. Keep a non-Mixin choice only when Mixin applied that prefix;
        // other agents (such as FreeHand) store raw routing IDs and must restore.
        if field.path == ["model"]
            && free_field
            && field.applied_value().is_some_and(names_mixin_model)
            && !actual.is_some_and(names_mixin_model)
        {
            continue;
        }
        set(
            &mut value,
            &field.path,
            get(&original, &field.path).cloned(),
        )?;
    }
    let encoded = encode(&value, entry.format)?;
    let empty_created = entry.original.is_none()
        && match entry.format {
            Format::Env | Format::Text => encoded.is_empty(),
            Format::Json | Format::Yaml | Format::Toml => {
                value.as_object().is_some_and(serde_json::Map::is_empty)
            }
        };
    if empty_created {
        Ok(RestoreAction::Remove)
    } else {
        Ok(RestoreAction::Write(encoded))
    }
}

fn plan_removal<'a>(
    journal: &'a Journal,
    free: &[&[&str]],
) -> anyhow::Result<Vec<(&'a Path, RestoreAction)>> {
    journal
        .entries
        .iter()
        .map(|entry| Ok((entry.path.as_path(), plan_entry_removal(entry, free)?)))
        .collect()
}

pub(super) fn remove_except(manifest: &Path, free: &[&[&str]]) -> anyhow::Result<()> {
    let Some(text) = read(manifest)? else {
        return Ok(());
    };
    let journal: Journal = serde_json::from_str(&text).context("parse framework undo journal")?;
    let restores = plan_removal(&journal, free)?;
    for (path, action) in restores {
        match action {
            RestoreAction::Skip => {}
            RestoreAction::Write(text) => write_owner_only(path, text.as_bytes())?,
            RestoreAction::Remove => match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("remove {}", path.display()));
                }
            },
        }
    }
    fs::remove_file(manifest)?;
    Ok(())
}
