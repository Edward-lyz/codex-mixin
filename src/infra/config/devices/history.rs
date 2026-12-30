//! Installation-local, encrypted compaction histories for inbound grants.

use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{Datelike, Utc};
use ring::{
    aead, digest, hmac,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use super::super::{
    StoredGatewayConfig,
    sharing::{Sharing, route_id},
    storage::{
        LockPurpose, load_or_create_config_key, load_stored_config_from_path_unlocked,
        lock_stored_config, stored_config_path,
    },
};

const MAX_FILE_BYTES: u64 = 500_000_000;
const PAGE_BYTES: u64 = 4096;
const MAX_RAW_BYTES: usize = 32 * 1024 * 1024;
const COMPRESSION_LEVEL: i32 = 9;
const DB_EXTENSION: &str = ".sqlite3";
const RESET_PREFIX: &str = ".reset-";
const KEY_PREFIX: &str = "key-";
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];

fn owner_tag(root: &hmac::Key, actual: &str) -> String {
    // Legacy bearers can be human-chosen. Do not publish an offline
    // verifier for guesses about the credential in the file name.
    let mut mac = hmac::Context::with_key(root);
    mac.update(b"mixin-history-owner-v1\0");
    mac.update(actual.as_bytes());
    format!(
        "{KEY_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(mac.sign().as_ref())
    )
}

pub(crate) fn key_owner(actual: &str) -> anyhow::Result<String> {
    let config = stored_config_path();
    let _lock = lock_stored_config(&config, LockPurpose::Write)?;
    let root = hmac::Key::new(hmac::HMAC_SHA256, &load_or_create_config_key(&config)?);
    Ok(owner_tag(&root, actual))
}

/// Legacy Context only identified the gateway. A sole key *today* is
/// insufficient: another key may have been revoked before the upgrade.
/// Read the credential and the timestamp of the same atomically published
/// config under the lock. Any intervening rewrite invalidates older sessions.
pub(crate) fn legacy_key(archive: &Path) -> anyhow::Result<Option<(String, i64)>> {
    let path = stored_config_path();
    let _lock = lock_stored_config(&path, LockPurpose::Write)?;
    let Some(config) = load_stored_config_from_path_unlocked(&path)? else {
        return Ok(None);
    };
    let (key, created) = match (
        config.gateway_api_key.as_deref(),
        config.gateway_api_keys.as_slice(),
    ) {
        (Some(key), []) => (key, None),
        (None, [key]) if key.created_at.is_empty() => (key.key.as_str(), None),
        (None, [key]) => {
            let Ok(start) = chrono::DateTime::parse_from_rfc3339(&key.created_at) else {
                return Ok(None);
            };
            (key.key.as_str(), Some(start.timestamp()))
        }
        _ => return Ok(None),
    };
    let Ok(saved) = fs::metadata(&path)?.modified() else {
        return Ok(None);
    };
    // Context stores whole seconds. The same second is unambiguous only
    // when the database itself was first created after this configuration.
    let before_archive = fs::metadata(archive)?
        .created()
        .is_ok_and(|birth| saved < birth);
    let since = chrono::DateTime::<Utc>::from(saved).timestamp() + i64::from(!before_archive);
    let root = hmac::Key::new(hmac::HMAC_SHA256, &load_or_create_config_key(&path)?);
    Ok(Some((
        owner_tag(&root, key),
        created.map_or(since, |at| at.max(since)),
    )))
}

fn is_owner(owner: &str) -> bool {
    if let Some(key) = owner.strip_prefix(KEY_PREFIX) {
        return URL_SAFE_NO_PAD
            .decode(key)
            .is_ok_and(|raw| raw.len() == digest::SHA256_OUTPUT_LEN);
    }
    uuid::Uuid::parse_str(owner).is_ok_and(|id| id.to_string() == owner)
}

fn directory(config: &Path) -> PathBuf {
    config.with_added_extension("history")
}

fn existing_directory(dir: &Path) -> anyhow::Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) => {
            ensure!(metadata.is_dir(), "invalid sharing history directory");
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("check sharing history directory"),
    }
}

fn database(config: &Path, owner: &str) -> PathBuf {
    directory(config).join(format!("{owner}{DB_EXTENSION}"))
}

fn active_share() -> anyhow::Result<Option<String>> {
    Sharing::read().map(|share| share.map(|share| route_id(share.secret)))
}

fn active_grant(grant: super::Grant, share: Option<&str>) -> Option<String> {
    // The invitation expiry governs redemption. A paired credential lasts
    // until revoked, and a share-bound credential lasts while its share exists.
    let digest = if grant.limits.unrestricted() {
        &grant.digest
    } else {
        &grant.scoped_digest
    };
    (grant.paired_at.is_some()
        && digest.len() == digest::SHA256_OUTPUT_LEN
        && grant
            .share
            .as_deref()
            .is_none_or(|route| Some(route) == share))
    .then_some(grant.id)
}

fn key_owners(path: &Path, config: &StoredGatewayConfig) -> anyhow::Result<HashSet<String>> {
    let root = hmac::Key::new(hmac::HMAC_SHA256, &load_or_create_config_key(path)?);
    Ok(config
        .gateway_api_key
        .as_deref()
        .into_iter()
        .chain(
            config
                .gateway_api_keys
                .iter()
                .map(|entry| entry.key.as_str()),
        )
        .map(|key| owner_tag(&root, key))
        .collect())
}

fn configured_key_owners(path: &Path) -> anyhow::Result<HashSet<String>> {
    let config = load_stored_config_from_path_unlocked(path)
        .map_err(|_| anyhow::anyhow!("read gateway authorization configuration"))?;
    config
        .as_ref()
        .map_or_else(|| Ok(HashSet::new()), |c| key_owners(path, c))
}

// An upgraded socket can outlive a CLI key revocation and a router reload.
pub(crate) fn active_key(owner: &str) -> anyhow::Result<bool> {
    let config = stored_config_path();
    let _lock = lock_stored_config(&config, LockPurpose::Read)?;
    Ok(configured_key_owners(&config)?.contains(owner))
}
fn is_active(config: &Path, owner: &str) -> anyhow::Result<bool> {
    if owner.starts_with(KEY_PREFIX) {
        return Ok(configured_key_owners(config)?.contains(owner));
    }
    let Some(grant) = super::load()?.into_iter().find(|grant| grant.id == owner) else {
        return Ok(false);
    };
    let share = if grant.share.is_some() {
        active_share()?
    } else {
        None
    };
    Ok(active_grant(grant, share.as_deref()).is_some())
}

struct Keys {
    index: hmac::Key,
    encryption: aead::LessSafeKey,
}

impl Keys {
    fn derive(config: &Path, owner: &str) -> anyhow::Result<Self> {
        // The config key is a random PRF key. Distinct labels keep the history
        // index and AEAD keys independent of one another and of config encryption.
        let root = hmac::Key::new(hmac::HMAC_SHA256, &load_or_create_config_key(config)?);
        let derive = |label: &[u8]| {
            let mut context = hmac::Context::with_key(&root);
            context.update(label);
            context.update(owner.as_bytes());
            context.sign()
        };
        let index = hmac::Key::new(
            hmac::HMAC_SHA256,
            derive(b"mixin-history-index-v1\0").as_ref(),
        );
        let encryption = aead::UnboundKey::new(
            &aead::AES_256_GCM,
            derive(b"mixin-history-body-v1\0").as_ref(),
        )
        .map_err(|_| anyhow::anyhow!("derive sharing history key"))?;
        Ok(Self {
            index,
            encryption: aead::LessSafeKey::new(encryption),
        })
    }

    fn entry(&self, scope: &str, id: &str, day: i32) -> hmac::Tag {
        let mut context = hmac::Context::with_key(&self.index);
        context.update(b"entry\0");
        context.update(&day.to_be_bytes());
        context.update(&(scope.len() as u64).to_be_bytes());
        context.update(scope.as_bytes());
        context.update(id.as_bytes());
        context.sign()
    }

    fn seal(&self, entry: &[u8], raw: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut body =
            zstd::bulk::compress(raw, COMPRESSION_LEVEL).context("compress sharing history")?;
        let mut nonce = [0; aead::NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("generate sharing history nonce"))?;
        self.encryption
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(entry),
                &mut body,
            )
            .map_err(|_| anyhow::anyhow!("encrypt sharing history"))?;
        body.extend_from_slice(&nonce);
        Ok(body)
    }

    fn open(&self, entry: &[u8], mut body: Vec<u8>) -> anyhow::Result<Vec<u8>> {
        let ciphertext_length = body
            .len()
            .checked_sub(aead::NONCE_LEN)
            .context("truncated sharing history envelope")?;
        let (ciphertext, nonce) = body.split_at_mut(ciphertext_length);
        let nonce = aead::Nonce::try_assume_unique_for_key(nonce)
            .map_err(|_| anyhow::anyhow!("invalid sharing history nonce"))?;
        let compressed = self
            .encryption
            .open_in_place(nonce, aead::Aad::from(entry), ciphertext)
            .map_err(|_| anyhow::anyhow!("authenticate sharing history"))?;
        let count = zstd::zstd_safe::get_frame_content_size(compressed)
            .ok()
            .flatten()
            .and_then(|bytes| usize::try_from(bytes).ok())
            .filter(|bytes| *bytes <= MAX_RAW_BYTES)
            .context("invalid sharing history frame size")?;
        zstd::bulk::decompress(compressed, count).context("decompress sharing history")
    }
}

fn day() -> i32 {
    Utc::now().date_naive().num_days_from_ce()
}

fn connect(path: &Path) -> anyhow::Result<Connection> {
    // SQLite NOFOLLOW rejects aliases in ancestor directories too (e.g.
    // the system temporary directory). Never follow the database leaf.
    let parent = path.parent().context("missing history directory")?;
    ensure!(existing_directory(parent)?, "missing history directory");
    let path = parent
        .canonicalize()?
        .join(path.file_name().context("missing history filename")?);
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(connection)
}

fn limit_pages(connection: &Connection) -> anyhow::Result<u64> {
    let size = connection.pragma_query_value(None, "page_size", |row| row.get::<_, u64>(0))?;
    ensure!(size == PAGE_BYTES, "unexpected sharing history page size");
    let max_pages = MAX_FILE_BYTES / PAGE_BYTES;
    let limit = connection.pragma_update_and_check(None, "max_page_count", max_pages, |row| {
        row.get::<_, u64>(0)
    })?;
    ensure!(
        limit == max_pages,
        "sharing history exceeded the database size limit"
    );
    Ok(max_pages)
}

fn fresh_database(path: &Path, day: i32) -> anyhow::Result<Connection> {
    let parent = path.parent().context("missing sharing history directory")?;
    if !existing_directory(parent)? {
        crate::platform::ensure_owner_only_dir(parent)?;
    }
    let temporary = tempfile::Builder::new()
        .prefix(RESET_PREFIX)
        .tempfile_in(parent)?;
    crate::platform::restrict_owner_only_file(temporary.path())?;
    {
        let connection = connect(temporary.path())?;
        connection.pragma_update(None, "page_size", PAGE_BYTES)?;
        connection.pragma_update(None, "auto_vacuum", "FULL")?;
        limit_pages(&connection)?;
        // LRU reads touch a small index without rewriting the payload.
        connection.execute_batch("BEGIN;
            CREATE TABLE metadata (day INTEGER NOT NULL);
            CREATE TABLE history (cache_key BLOB NOT NULL PRIMARY KEY, body BLOB NOT NULL);
            CREATE TABLE recency (cache_key BLOB NOT NULL PRIMARY KEY REFERENCES history(cache_key) ON DELETE CASCADE,
                                  touched INTEGER NOT NULL);
            CREATE INDEX history_lru ON recency(touched);")?;
        connection.execute("INSERT INTO metadata VALUES (?1)", [day])?;
        connection.execute_batch("COMMIT")?;
    }
    // Publish a complete empty database at rollover without journaling a
    // full day's worth of old ciphertext, and leave no rollover gap for readers.
    crate::platform::persist_temp_path(temporary.into_temp_path(), path)?;
    crate::platform::sync_published_file(path, None)?;
    let connection = connect(path)?;
    limit_pages(&connection)?;
    Ok(connection)
}

fn open_day(path: &Path, day: i32, create: bool) -> anyhow::Result<Option<Connection>> {
    if !existing_directory(path.parent().context("missing sharing history directory")?)?
        || !path.try_exists()?
    {
        return if create {
            fresh_database(path, day).map(Some)
        } else {
            Ok(None)
        };
    }
    let connection = connect(path)?;
    limit_pages(&connection)?;
    let previous: i32 = connection.query_row("SELECT day FROM metadata", [], |row| row.get(0))?;
    if previous != day {
        drop(connection);
        return fresh_database(path, day).map(Some);
    }
    Ok(Some(connection))
}

fn touch(connection: &Connection, entry: &[u8]) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO recency VALUES (?1, (SELECT coalesce(max(touched), 0) + 1 FROM recency))
        ON CONFLICT(cache_key) DO UPDATE SET touched=excluded.touched",
        [entry],
    )?;
    Ok(())
}

fn evict_oldest(connection: &Connection, entry: &[u8]) -> rusqlite::Result<bool> {
    Ok(connection.execute(
        "DELETE FROM history WHERE cache_key=(
        SELECT cache_key FROM recency WHERE cache_key<>?1 ORDER BY touched LIMIT 1)",
        [entry],
    )? != 0)
}

fn store(connection: &mut Connection, entry: &[u8], body: &[u8]) -> anyhow::Result<()> {
    let max_pages = limit_pages(connection)?;
    let transaction = connection.transaction()?;
    transaction.execute("DELETE FROM history WHERE cache_key=?1", [entry])?;
    // SQLite spends some bytes per overflow page and may split the B-trees.
    // Leave room for those pages before retrying a write at the physical cap.
    let needed = (body.len() as u64).div_ceil(PAGE_BYTES - 32) + 16;
    loop {
        let pages: u64 = transaction.pragma_query_value(None, "page_count", |row| row.get(0))?;
        let free: u64 = transaction.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        if pages - free + needed <= max_pages || !evict_oldest(&transaction, entry)? {
            break;
        }
    }
    transaction.execute("INSERT INTO history VALUES (?1, ?2)", params![entry, body])?;
    touch(&transaction, entry)?;
    transaction.commit()?;
    Ok(())
}

pub(crate) fn put(owner: &str, scope: &str, id: &str, raw: &[u8]) -> anyhow::Result<()> {
    ensure!(is_owner(owner), "invalid sharing history owner");
    ensure!(
        raw.len() <= MAX_RAW_BYTES,
        "sharing history exceeds size limit"
    );
    let config = stored_config_path();
    let path = database(&config, owner);
    let (keys, entry, today) = {
        let _lock = lock_stored_config(&config, LockPurpose::Write)?;
        ensure!(
            is_active(&config, owner)?,
            "sharing history authorization revoked"
        );
        let keys = Keys::derive(&config, owner)?;
        let today = day();
        let entry = keys.entry(scope, id, today);
        (keys, entry, today)
    };
    let body = keys.seal(entry.as_ref(), raw)?;
    let _lock = lock_stored_config(&config, LockPurpose::Write)?;
    ensure!(
        is_active(&config, owner)?,
        "sharing history authorization revoked"
    );
    ensure!(day() == today, "sharing history expired during encryption");
    let mut connection = open_day(&path, today, true)?.context("open sharing history for write")?;
    // A successful full resend repairs even a previously corrupt copy.
    store(&mut connection, entry.as_ref(), &body)
}
pub(crate) fn get(owner: &str, scope: &str, id: &str) -> anyhow::Result<Option<Vec<u8>>> {
    ensure!(is_owner(owner), "invalid sharing history owner");
    let config = stored_config_path();
    let path = database(&config, owner);
    if !path.try_exists()? {
        return Ok(None);
    }
    let (keys, entry, body) = {
        let _lock = lock_stored_config(&config, LockPurpose::Write)?;
        if !is_active(&config, owner)? {
            return Ok(None);
        }
        let today = day();
        let Some(connection) = open_day(&path, today, false)? else {
            return Ok(None);
        };
        let keys = Keys::derive(&config, owner)?;
        let entry = keys.entry(scope, id, today);
        let maximum =
            zstd::zstd_safe::compress_bound(MAX_RAW_BYTES) + aead::MAX_TAG_LEN + aead::NONCE_LEN;
        let body: Option<Vec<u8>> = connection
            .query_row(
                "SELECT CASE WHEN length(body)<=?2 THEN body END FROM history WHERE cache_key=?1",
                params![entry.as_ref(), maximum],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()?
            .map(|body| body.context("sharing history ciphertext exceeds size limit"))
            .transpose()?;
        let Some(body) = body else {
            return Ok(None);
        };
        touch(&connection, entry.as_ref())?;
        (keys, entry, body)
    };
    keys.open(entry.as_ref(), body).map(Some)
}

fn remove_file(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("remove sharing history"),
    }
}

fn remove_database(path: &Path) -> anyhow::Result<()> {
    remove_file(path)?;
    for suffix in SIDECARS {
        remove_file(&path.with_file_name(format!(
                "{}{}",
                path.file_name()
                    .context("missing history filename")?
                    .to_string_lossy(),
                suffix
            )))?;
    }
    Ok(())
}

pub(super) fn remove_revoked<'a>(owners: impl IntoIterator<Item = &'a str>) -> anyhow::Result<()> {
    let config = stored_config_path();
    if !existing_directory(&directory(&config))? {
        return Ok(());
    }
    for owner in owners {
        ensure!(is_owner(owner), "invalid sharing history owner");
        remove_database(&database(&config, owner))?;
    }
    Ok(())
}

// The caller holds the config publication lock and has removed the share.
pub(in super::super) fn remove_share(share: &str) -> anyhow::Result<()> {
    let grants = super::load()?;
    remove_revoked(
        grants
            .iter()
            .filter(|grant| grant.share.as_deref() == Some(share))
            .map(|grant| grant.id.as_str()),
    )
}

fn owner_from_filename(name: &str) -> Option<&str> {
    SIDECARS
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name)
        .strip_suffix(DB_EXTENSION)
        .filter(|owner| is_owner(owner))
}

// The caller holds the publication lock and has already saved the new snapshot.
pub(in super::super) fn remove_inactive_keys(
    path: &Path,
    config: &StoredGatewayConfig,
) -> anyhow::Result<()> {
    let dir = directory(path);
    if !existing_directory(&dir)? {
        return Ok(());
    }
    let active = key_owners(path, config)?;
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if let Some(owner) = name.to_str().and_then(owner_from_filename)
            && owner.starts_with(KEY_PREFIX)
            && !active.contains(owner)
        {
            remove_database(&database(path, owner))?;
        }
    }
    Ok(())
}

pub(crate) fn sweep() -> anyhow::Result<()> {
    let config = stored_config_path();
    let dir = directory(&config);
    if !existing_directory(&dir)? {
        return Ok(());
    }
    let _lock = lock_stored_config(&config, LockPurpose::Write)?;
    let mut owners = HashSet::new();
    let mut failures = 0;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(RESET_PREFIX) {
            if let Err(error) = remove_file(&entry.path()) {
                tracing::warn!(%error, "cannot retire temporary history");
                failures += 1;
            }
            continue;
        }
        if let Some(owner) = owner_from_filename(name) {
            owners.insert(owner.to_owned());
        }
    }
    let share = active_share()?;
    let grants: HashSet<_> = super::load()?
        .into_iter()
        .filter_map(|grant| active_grant(grant, share.as_deref()))
        .collect();
    let keys = if owners.iter().any(|owner| owner.starts_with(KEY_PREFIX)) {
        configured_key_owners(&config)?
    } else {
        HashSet::new()
    };
    let today = day();
    for owner in owners {
        let path = database(&config, &owner);
        let result = if grants.contains(&owner) || keys.contains(&owner) {
            open_day(&path, today, false).map(drop)
        } else {
            remove_database(&path)
        };
        if let Err(error) = result {
            tracing::warn!(%error, "one history could not be maintained");
            failures += 1;
        }
    }
    ensure!(
        failures == 0,
        "{failures} sharing history maintenance failures"
    );
    Ok(())
}
