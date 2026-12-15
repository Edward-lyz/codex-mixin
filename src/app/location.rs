//! Blocking state-home relocation. The old tree remains a recovery copy;
//! the only switch visible to new processes is the small location file.

use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, ensure};
use serde::Serialize;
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
pub struct ClientChange {
    path: PathBuf,
    before: Vec<u8>,
    after: Vec<u8>,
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
        let mut locks = Vec::new();
        let active = if self.recover_default {
            &self.destination
        } else {
            &self.source
        };
        if active.try_exists()? {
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
                fs2::FileExt::try_lock_exclusive(&file)
                    .context("configuration is being updated")?;
                locks.push(file);
            }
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
        let mut applied = 0;
        let result = (|| -> anyhow::Result<()> {
            for change in &changes {
                ensure!(
                    fs::read(&change.path)? == change.before,
                    "client settings changed during relocation: {}",
                    change.path.display()
                );
                platform::write_atomic_if_changed(&change.path, &change.after)?;
                applied += 1;
            }
            if let Some(stage) = &stage {
                // Only remove an empty directory. Refuse a directory that
                // gained files while the transfer was being prepared.
                if self.destination.try_exists()? {
                    fs::remove_dir(&self.destination)?;
                }
                fs::rename(stage.path(), &self.destination)?;
            }
            if self.destination == platform::default_mixin_home() {
                fs::remove_file(&location)?;
            } else {
                platform::write_owner_only(&location, &serde_json::to_vec(&self.destination)?)?;
            }
            platform::load_mixin_location(false)
        })();
        if let Err(error) = result {
            self.rollback(&changes[..applied])
                .with_context(|| format!("relocation failed: {error:#}; rollback incomplete"))?;
            if let Some(stage) = &stage
                && !stage.path().try_exists()?
                && self.owns_destination()
            {
                // Publication never completed. Return our copy to the
                // private temporary directory for normal TempDir cleanup.
                fs::rename(&self.destination, stage.path())?;
            }
            return Err(error);
        }
        Ok(changes)
    }

    fn client_changes(
        &self,
        [pi_path, opencode_path, codex_home]: &[PathBuf; 3],
    ) -> anyhow::Result<Vec<ClientChange>> {
        let mut changes = Vec::new();
        // Only these two client adapters store a file reference instead of
        // an inline credential. Verify ownership against the old path first.
        for (path, key, pointer) in [
            (pi_path, "pi-api-key", "/providers/codex-mixin"),
            (opencode_path, "opencode-api-key", "/provider/codex-mixin"),
        ] {
            let old = self.source.join(key);
            let key_root = if self.recover_default {
                &self.destination
            } else {
                &self.source
            };
            if !key_root.join(key).is_file() || !path.try_exists()? {
                continue;
            }
            let before = fs::read(path)?;
            let mut document: serde_json::Value = serde_json::from_slice(&before)
                .with_context(|| format!("inspect client config {}", path.display()))?;
            let Some(provider) = document.pointer_mut(pointer) else {
                continue;
            };
            let new = self.destination.join(key);
            if path == pi_path && pi::provider_is_managed(provider, &old) {
                provider["apiKey"] = pi::key_reference(&new).into();
            } else if path == opencode_path && opencode::provider_is_managed(provider, &old) {
                provider["options"]["apiKey"] = opencode::key_reference(&new).into();
            } else {
                continue;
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
        let path = codex_home.join("skills/.system/imagegen/scripts/image_gen.py");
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

    fn owns_destination(&self) -> bool {
        !self.destination.is_symlink()
            && fs::read(self.destination.join(".mixin-state"))
                .is_ok_and(|marker| marker == self.transfer.as_bytes())
    }

    pub fn rollback_restart(&self, changes: &[ClientChange]) -> anyhow::Result<Option<PathBuf>> {
        self.rollback(changes)?;
        if self.recover_default || !self.owns_destination() {
            return Ok(None);
        }
        // Once the gateway has run, new data may exist. Preserve it in a
        // private sibling rather than deleting it or blocking a fresh retry.
        let recovery = tempfile::Builder::new()
            .prefix(".mixin-recovery-")
            .tempdir_in(parent_for(&self.destination)?)?;
        platform::restrict_owner_only_dir(recovery.path())?;
        let path = recovery.path().join("state");
        fs::rename(&self.destination, &path)?;
        let _ = recovery.keep();
        Ok(Some(path))
    }

    fn rollback(&self, changes: &[ClientChange]) -> anyhow::Result<()> {
        let location = platform::mixin_location_file()?;
        if let Some(bytes) = &self.previous {
            platform::write_owner_only(&location, bytes)?;
        } else if location.try_exists()? {
            fs::remove_file(location)?;
        }
        platform::load_mixin_location(self.recover_default)?;
        let mut conflicts = Vec::new();
        for change in changes.iter().rev() {
            if !fs::read(&change.path).is_ok_and(|current| current == change.after)
                || platform::write_atomic_if_changed(&change.path, &change.before).is_err()
            {
                conflicts.push(change.path.display().to_string());
            }
        }
        ensure!(
            conflicts.is_empty(),
            "could not restore client settings: {}",
            conflicts.join(", ")
        );
        Ok(())
    }
}

fn parent_for(path: &Path) -> anyhow::Result<&Path> {
    path.parent().context("missing destination parent")
}
