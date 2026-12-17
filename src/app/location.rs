//! Blocking state-home relocation. The old tree remains a recovery copy;
//! the only switch visible to new processes is the small location file.

use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::clients::{opencode, pi};
use crate::{config, platform};

// SQLite owns these files and their journals. Copying an active WAL as an
// ordinary file can lose commits even if the resulting database passes checks.
const DATABASES: &[&str] = &[
    "context.db",
    crate::usage::USAGE_LEDGER_FILENAME,
    "quota-warmup.sqlite",
];

// Keep the byte-for-byte original until the gateway has restarted. A
// rollback may replace only the exact revision written by this operation.
#[derive(Deserialize, Serialize)]
pub struct ClientChange {
    path: PathBuf,
    before: Vec<u8>,
    after: Vec<u8>,
}

// The location file is the commit point. A crash before it changes must
// undo client edits; after it changes, the new references are authoritative.
#[derive(Deserialize, Serialize)]
struct PendingSwitch {
    source: PathBuf,
    destination: PathBuf,
    // Only a newly published copy has this marker. An offline reset uses
    // the original default folder, which must never be moved aside.
    #[serde(default)]
    transfer: Option<uuid::Bytes>,
    changes: Vec<ClientChange>,
}

impl PendingSwitch {
    fn reconcile(&self, active: &Path) -> anyhow::Result<Vec<PathBuf>> {
        ensure!(
            active == self.source || active == self.destination,
            "state location changed outside the interrupted migration"
        );
        let mut conflicts = Vec::new();
        for change in &self.changes {
            let (expected, desired) = if active == self.destination {
                (&change.before, &change.after)
            } else {
                (&change.after, &change.before)
            };
            ensure!(change.path.is_absolute(), "invalid client recovery path");
            if change.path.is_symlink() || !change.path.is_file() {
                conflicts.push(change.path.clone());
                continue;
            }
            let current = fs::read(&change.path)?;
            if current == *desired {
                continue;
            }
            if current != *expected {
                conflicts.push(change.path.clone());
                continue;
            }
            platform::write_atomic_if_changed(&change.path, desired)?;
        }
        Ok(conflicts)
    }

    // A published tree may already contain new writes. Preserve rather than
    // delete it, and never move an unrelated directory into recovery.
    fn preserve_copy(&self) -> anyhow::Result<Option<PathBuf>> {
        let Some(marker) = self.transfer else {
            return Ok(None);
        };
        if self.destination.is_symlink()
            || !fs::read(self.destination.join(".mixin-state")).is_ok_and(|bytes| bytes == marker)
        {
            return Ok(None);
        }
        let recovery = tempfile::Builder::new()
            .prefix(".mixin-recovery-")
            .tempdir_in(parent_for(&self.destination)?)?;
        platform::restrict_owner_only_dir(recovery.path())?;
        let path = recovery.path().join("state");
        fs::rename(&self.destination, &path)?;
        let _ = recovery.keep();
        Ok(Some(path))
    }
}

/// Called at CLI bootstrap before logging or writing to a selected tree.
/// An explicit portable configuration does not own this user's journal.
pub fn load_location(allow_offline: bool) -> anyhow::Result<Option<String>> {
    if std::env::var_os("CODEX_MIXIN_SERVICE_LOCATION").is_none()
        && ["CODEX_GATEWAY_CONFIG", "CODEX_MIXIN_HOME"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|p| !p.is_empty()))
    {
        platform::load_mixin_location(allow_offline)?;
        return Ok(None);
    }
    let location = match std::env::var_os("CODEX_MIXIN_SERVICE_LOCATION") {
        Some(path) => PathBuf::from(path),
        None => platform::mixin_location_file()?,
    };
    let journal = location.with_extension("pending");
    if !journal.try_exists()? {
        platform::load_mixin_location(allow_offline)?;
        return Ok(None);
    }
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(location.with_extension("lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .context("state relocation in progress; retry the command")?;
    let mut notice = None;
    if journal.try_exists()? {
        ensure!(!journal.is_symlink(), "invalid state recovery journal");
        let pending: PendingSwitch = serde_json::from_slice(&fs::read(&journal)?)?;
        let selected = if location.try_exists()? {
            serde_json::from_slice::<PathBuf>(&fs::read(&location)?)?
        } else {
            platform::default_mixin_home()
        };
        let conflicts = pending.reconcile(&selected)?;
        if conflicts.is_empty() {
            if selected == pending.source
                && let Some(path) = pending.preserve_copy()?
            {
                notice = Some(format!(
                    "interrupted state copy retained at {}",
                    path.display()
                ));
            }
            fs::remove_file(journal)?;
        } else {
            // An external edit is authoritative. Keep the private snapshots
            // for manual comparison without blocking subsequent CLI launches.
            let archive = location.with_extension(format!("conflict-{}", uuid::Uuid::new_v4()));
            fs::rename(&journal, &archive)?;
            let message = format!(
                "preserved changed or deleted client files {conflicts:?}; review {} and retry",
                archive.display()
            );
            ensure!(allow_offline, "{message}");
            notice = Some(message);
        }
    }
    platform::load_mixin_location(allow_offline)?;
    Ok(notice)
}

#[derive(Serialize)]
pub struct Relocation {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub bytes: u64,
    pub dry_run: bool,
    pub recover_default: bool,
    #[serde(skip)]
    previous: Option<Vec<u8>>,
    #[serde(skip)]
    transfer: uuid::Uuid,
    #[serde(skip)]
    _lock: Option<fs::File>,
}

pub fn location_source() -> &'static str {
    for key in ["CODEX_GATEWAY_CONFIG", "CODEX_MIXIN_HOME"] {
        if std::env::var_os(key).is_some_and(|value| !value.is_empty()) {
            return key;
        }
    }
    if platform::mixin_config_path() == platform::default_mixin_home().join("config.json") {
        "default"
    } else {
        "saved"
    }
}

impl Relocation {
    pub fn plan(path: Option<PathBuf>, dry_run: bool) -> anyhow::Result<Self> {
        let selection = location_source();
        ensure!(
            matches!(selection, "default" | "saved"),
            "unset {selection} before relocating state"
        );
        let location = platform::mixin_location_file()?;
        let lock = if dry_run {
            None
        } else {
            // The lock must not move with the state tree. Hold it until the
            // service has accepted the new location or rollback completes.
            let parent = location.parent().context("missing location parent")?;
            platform::ensure_owner_only_dir(parent)?;
            let lock = fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(location.with_extension("lock"))?;
            fs2::FileExt::try_lock_exclusive(&lock).context("another relocation is in progress")?;
            ensure!(
                !location.with_extension("pending").try_exists()?,
                "a previous relocation was interrupted; retry to recover it first"
            );
            platform::load_mixin_location(path.is_none())?;
            Some(lock)
        };
        let source = config::stored_config_path()
            .parent()
            .context("missing state directory")?
            .to_owned();
        let recover_default = path.is_none()
            && location_source() == "saved"
            && !source.join(".mixin-state").is_file();
        let destination = path.unwrap_or_else(platform::default_mixin_home);
        let previous = if location.try_exists()? {
            Some(fs::read(&location)?)
        } else {
            None
        };
        if recover_default {
            ensure!(
                !destination.is_symlink() && destination != source,
                "invalid default recovery directory"
            );
            let backup = destination.join("config.json");
            ensure!(
                backup.is_file()
                    && !backup.is_symlink()
                    && config::load_stored_config_from_path_unlocked(&backup)?.is_some(),
                "no readable default recovery copy; reconnect the original volume"
            );
            return Ok(Self {
                source,
                destination,
                bytes: 0,
                dry_run,
                recover_default,
                previous,
                transfer: uuid::Uuid::new_v4(),
                _lock: lock,
            });
        }
        ensure!(
            destination.is_absolute()
                && destination.file_name().is_some()
                && !destination
                    .components()
                    .any(|part| part == Component::ParentDir)
                && destination
                    .to_str()
                    .is_some_and(|s| !s.chars().any(char::is_control)),
            "choose a normalized absolute directory path"
        );
        let parent = destination.parent().context("missing destination parent")?;
        let target = parent
            .canonicalize()
            .context("destination parent must exist")?
            .join(
                destination
                    .file_name()
                    .context("invalid destination name")?,
            );
        let current = if source.try_exists()? {
            ensure!(
                !source.is_symlink(),
                "refusing to relocate a linked state directory"
            );
            source.canonicalize()?
        } else {
            source
                .parent()
                .context("missing source parent")?
                .canonicalize()?
                .join(source.file_name().context("missing source name")?)
        };
        ensure!(
            !target.starts_with(&current)
                && !current.starts_with(&target)
                && !location.starts_with(&destination)
                && !location.starts_with(&source),
            "state directories and the location record must be independent"
        );
        ensure!(
            !destination.is_symlink()
                && (!destination.try_exists()? || fs::read_dir(&destination)?.next().is_none()),
            "choose a new or empty directory; move any previous backup aside first"
        );
        let mut plan = Self {
            source,
            destination,
            bytes: 0,
            dry_run,
            recover_default,
            previous,
            transfer: uuid::Uuid::new_v4(),
            _lock: lock,
        };
        plan.bytes = plan.visit(None)?;
        ensure!(
            fs2::available_space(parent_for(&plan.destination)?)? >= plan.bytes,
            "not enough free space for the state directory"
        );
        config::load_stored_config_read_only()?;
        Ok(plan)
    }

    fn visit(&self, stage: Option<&Path>) -> anyhow::Result<u64> {
        if !self.source.try_exists()? {
            return Ok(0);
        }
        let mut bytes = 0u64;
        for entry in WalkDir::new(&self.source)
            .min_depth(1)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                // The installed Windows binary stays in bin. Process metadata,
                // locks and shared-memory indexes are rebuilt by their owners.
                !(entry.depth() == 1
                    && (matches!(
                        name.as_ref(),
                        "runtime.json"
                            | "daemon.json"
                            | "bin"
                            | "context.locks"
                            | "agent-launchers"
                            | ".mixin-state"
                            | "agent-updates"
                    ) || name.ends_with(".lock")
                        || name.starts_with("config.json.tmp.")))
            })
        {
            let entry = entry?;
            let relative = entry.path().strip_prefix(&self.source)?;
            let kind = entry.file_type();
            ensure!(
                !relative.starts_with("codex-restore") || entry.file_name() != "transaction.json",
                "finish pending Codex recovery before relocating"
            );
            ensure!(
                !relative.starts_with("framework-integrations")
                    || !entry
                        .file_name()
                        .to_string_lossy()
                        .ends_with(".startup.json"),
                "disconnect the shell integration for {} before relocating; reconnect it afterwards",
                relative.display()
            );
            // The versioned DUCX directory is selected by a managed link.
            // Never walk through a link or keep a reference to the old tree.
            if kind.is_symlink() && relative == Path::new("ducx/home/.baidu-cx/baidu-cx") {
                let target = entry.path().canonicalize()?;
                let parent = entry
                    .path()
                    .parent()
                    .context("missing DUCX parent")?
                    .canonicalize()?;
                ensure!(
                    target.is_dir() && target.parent() == Some(&parent),
                    "DUCX version link points outside the managed install"
                );
                if let Some(stage) = stage {
                    let name = target.file_name().context("missing DUCX version")?;
                    platform::replace_symlink(&stage.join(relative), Path::new(name))?;
                }
                continue;
            }
            ensure!(
                kind.is_dir() || kind.is_file(),
                "refusing link or special file: {}",
                relative.display()
            );
            let metadata = entry.metadata()?;
            if kind.is_file() {
                bytes = bytes
                    .checked_add(metadata.len())
                    .context("state size overflow")?;
            }
            let Some(stage) = stage else {
                continue;
            };
            if entry.depth() == 1
                && DATABASES.iter().any(|name| {
                    entry
                        .file_name()
                        .to_str()
                        .and_then(|s| s.strip_prefix(name))
                        .is_some_and(|suffix| matches!(suffix, "" | "-wal" | "-shm" | "-journal"))
                })
            {
                continue;
            }
            let to = stage.join(relative);
            if kind.is_dir() {
                fs::create_dir(&to)?;
            } else {
                ensure!(
                    fs::copy(entry.path(), &to)? == metadata.len()
                        && entry.path().metadata()?.modified()? == metadata.modified()?,
                    "file changed during copy: {}",
                    relative.display()
                );
            }
        }
        Ok(bytes)
    }

    pub fn publish(&self, clients: &[PathBuf; 3]) -> anyhow::Result<Vec<ClientChange>> {
        ensure!(!self.dry_run, "cannot publish a dry run");
        let publication = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(platform::mixin_location_file()?.with_extension("publish-lock"))?;
        fs2::FileExt::try_lock_exclusive(&publication)
            .context("configuration is being updated; retry relocation")?;
        let mut locks = Vec::new();
        let active = if self.recover_default {
            &self.destination
        } else {
            &self.source
        };
        if !active.try_exists()? {
            ensure!(
                !self.recover_default && *active == platform::default_mixin_home(),
                "state volume is unavailable"
            );
            platform::ensure_owner_only_dir(active)?;
        }
        for name in [
            "agent-integration.lock",
            "config.json.lock",
            "ducx-report-queue.lock",
        ] {
            let file = fs::File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(active.join(name))?;
            fs2::FileExt::try_lock_exclusive(&file).context("configuration is being updated")?;
            locks.push(file);
        }
        let changes = self.client_changes(clients)?;
        if self.recover_default {
            ensure!(
                !self.source.join(".mixin-state").is_file(),
                "volume reconnected; retry relocation"
            );
            return self.switch_location(changes, None);
        }
        let mut database_locks = Vec::new();
        for name in DATABASES {
            let path = self.source.join(name);
            if !path.try_exists()? {
                continue;
            }
            ensure!(
                path.is_file() && !path.is_symlink(),
                "invalid state database: {name}"
            );
            let db = rusqlite::Connection::open_with_flags(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            )?;
            // Reserve each writer until publication. Use a separate read
            // connection for the backup: SQLite cannot back up its own write transaction.
            db.execute_batch("BEGIN IMMEDIATE")
                .with_context(|| format!("state database is busy: {name}"))?;
            database_locks.push((path, db));
        }
        let stage = self.copy_state(&database_locks)?;
        self.switch_location(changes, Some(stage))
    }

    fn copy_state(
        &self,
        databases: &[(PathBuf, rusqlite::Connection)],
    ) -> anyhow::Result<tempfile::TempDir> {
        let parent = parent_for(&self.destination)?;
        let stage = tempfile::Builder::new()
            .prefix(".mixin-transfer-")
            .tempdir_in(parent)?;
        platform::restrict_owner_only_dir(stage.path())?;
        self.visit(Some(stage.path()))?;
        let config_path = stage.path().join("config.json");
        if let Some(mut stored) = config::load_stored_config_from_path(&config_path)? {
            let mut changed = false;
            for provider in &mut stored.providers {
                let policy = &mut provider.request_policy;
                for executable in [
                    &mut policy.ducx_executable,
                    &mut policy.data_report_executable,
                ]
                .into_iter()
                .flatten()
                {
                    if let Ok(relative) = executable.strip_prefix(self.source.join("ducx")) {
                        *executable = self.destination.join("ducx").join(relative);
                        changed = true;
                    }
                }
            }
            if changed {
                config::save_stored_config_to_path(&config_path, &stored)?;
            }
        }
        for (source, _) in databases {
            let name = source.file_name().context("database name missing")?;
            let path = stage.path().join(name);
            let reader = rusqlite::Connection::open_with_flags(
                source,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            reader.backup(rusqlite::MAIN_DB, &path, rusqlite::backup::NO_PROGRESS)?;
            platform::restrict_owner_only_file(&path)?;
            let connection = rusqlite::Connection::open_with_flags(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            let check: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
            ensure!(
                check == "ok",
                "database integrity check failed: {}",
                path.display()
            );
        }
        platform::write_owner_only(&stage.path().join(".mixin-state"), self.transfer.as_bytes())?;
        Ok(stage)
    }

    fn switch_location(
        &self,
        changes: Vec<ClientChange>,
        stage: Option<tempfile::TempDir>,
    ) -> anyhow::Result<Vec<ClientChange>> {
        let location = platform::mixin_location_file()?;
        let journal = location.with_extension("pending");
        let pending = PendingSwitch {
            source: self.source.clone(),
            destination: self.destination.clone(),
            transfer: stage.as_ref().map(|_| *self.transfer.as_bytes()),
            changes,
        };
        // Persist recovery information before the first visible change.
        platform::write_owner_only(&journal, &serde_json::to_vec(&pending)?)?;
        let result = (|| -> anyhow::Result<()> {
            if let Some(stage) = &stage {
                if self.destination.try_exists()? {
                    fs::remove_dir(&self.destination)?;
                }
                fs::rename(stage.path(), &self.destination)?;
            }
            let conflicts = pending.reconcile(&self.destination)?;
            ensure!(
                conflicts.is_empty(),
                "client settings changed during relocation: {conflicts:?}"
            );
            if self.destination == platform::default_mixin_home() {
                fs::remove_file(&location)?;
            } else {
                platform::write_owner_only(&location, &serde_json::to_vec(&self.destination)?)?;
            }
            platform::load_mixin_location(false)?;
            fs::remove_file(&journal)?;
            Ok(())
        })();
        if let Err(error) = result {
            self.rollback(&pending)
                .with_context(|| format!("relocation failed: {error:#}; rollback incomplete"))?;
            if let Some(path) = pending.preserve_copy()? {
                return Err(error.context(format!("state copy retained at {}", path.display())));
            }
            return Err(error);
        }
        Ok(pending.changes)
    }

    pub fn client_changes(
        &self,
        [pi_path, opencode_path, codex_home]: &[PathBuf; 3],
    ) -> anyhow::Result<Vec<ClientChange>> {
        let mut changes = Vec::new();
        // Only these two client adapters store a file reference instead of
        // an inline credential. Verify ownership against the old path first.
        for (path, key, pointer, hint) in [
            (
                pi_path,
                "pi-api-key",
                "/providers/codex-mixin",
                "PI_CODING_AGENT_DIR",
            ),
            (
                opencode_path,
                "opencode-api-key",
                "/provider/codex-mixin",
                "OPENCODE_CONFIG",
            ),
        ] {
            let old = self.source.join(key);
            let key_root = if self.recover_default {
                &self.destination
            } else {
                &self.source
            };
            if !key_root.join(key).is_file() {
                continue;
            }
            let before = fs::read(path).with_context(|| format!(
                "cannot locate the client using {key}; set {hint} to its actual location or disconnect it before relocating and reconnect afterwards"
            ))?;
            let mut document: serde_json::Value = serde_json::from_slice(&before)
                .with_context(|| format!("inspect client config {}", path.display()))?;
            let provider = document.pointer_mut(pointer).with_context(|| format!(
                "cannot find the managed client using {key}; check {hint} or disconnect it before relocating"
            ))?;
            let new = self.destination.join(key);
            if path == pi_path && pi::provider_is_managed(provider, &old) {
                provider["apiKey"] = pi::key_reference(&new).into();
            } else if path == opencode_path && opencode::provider_is_managed(provider, &old) {
                provider["options"]["apiKey"] = opencode::key_reference(&new).into();
            } else {
                anyhow::bail!(
                    "client does not reference {key}; check {hint} or disconnect it before relocating"
                );
            }
            ensure!(!path.is_symlink(), "cannot update a linked client config");
            let mut after = serde_json::to_vec_pretty(&document)?;
            after.push(b'\n');
            changes.push(ClientChange {
                path: path.clone(),
                before,
                after,
            });
        }
        // Recovery can run from a different working directory than relocation.
        let path =
            std::path::absolute(codex_home.join("skills/.system/imagegen/scripts/image_gen.py"))?;
        if path.is_file() {
            let before = fs::read(&path)?;
            if let Some(after) =
                super::provider::skill::relocated_wrapper(&before, &self.source, &self.destination)?
            {
                ensure!(!path.is_symlink(), "cannot update a linked Codex wrapper");
                changes.push(ClientChange {
                    path,
                    before,
                    after,
                });
            }
        }
        Ok(changes)
    }

    pub fn rollback_restart(&self, changes: Vec<ClientChange>) -> anyhow::Result<Option<PathBuf>> {
        let publication = fs::File::options()
            .read(true)
            .write(true)
            .open(platform::mixin_location_file()?.with_extension("publish-lock"))?;
        fs2::FileExt::lock_exclusive(&publication)?;
        let pending = PendingSwitch {
            source: self.source.clone(),
            destination: self.destination.clone(),
            transfer: (!self.recover_default).then_some(*self.transfer.as_bytes()),
            changes,
        };
        platform::write_owner_only(
            &platform::mixin_location_file()?.with_extension("pending"),
            &serde_json::to_vec(&pending)?,
        )?;
        self.rollback(&pending)?;
        pending.preserve_copy()
    }

    fn rollback(&self, pending: &PendingSwitch) -> anyhow::Result<()> {
        let location = platform::mixin_location_file()?;
        if let Some(bytes) = &self.previous {
            platform::write_owner_only(&location, bytes)?;
        } else if location.try_exists()? {
            fs::remove_file(&location)?;
        }
        let conflicts = pending.reconcile(&self.source)?;
        platform::load_mixin_location(self.recover_default)?;
        let journal = location.with_extension("pending");
        if !conflicts.is_empty() {
            let archive = location.with_extension(format!("conflict-{}", self.transfer));
            fs::rename(journal, &archive)?;
            anyhow::bail!(
                "client edits preserved: {conflicts:?}; review {}",
                archive.display()
            );
        }
        fs::remove_file(journal)?;
        Ok(())
    }
}

fn parent_for(path: &Path) -> anyhow::Result<&Path> {
    path.parent().context("missing destination parent")
}
