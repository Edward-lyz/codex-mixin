use super::StoredGatewayConfig;
use super::migration::parse_stored_config;
use super::{
    validate_failover_model_references, validate_failover_routes, validate_fusion_model_references,
    validate_fusion_profiles,
};
use crate::config::ensure_config_version;
use crate::error::{ErrorReason, ReasonedError};
use crate::provider::{CONFIG_VERSION, ProviderRegistry};
use anyhow::{Context, anyhow};
use base64::Engine;
use fs2::FileExt;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;

const CONFIG_ENCRYPTION: &str = "aes-256-gcm";
const CONFIG_KEY_BYTES: usize = 32;
const CONFIG_NONCE_BYTES: usize = 12;
const MAX_CONFIG_BACKUP_BYTES: u64 = 16 * 1024 * 1024;

#[derive(serde::Deserialize, serde::Serialize)]
struct EncryptedConfig {
    encryption: String,
    nonce: String,
    ciphertext: String,
}
pub fn ensure_compaction_secret() -> anyhow::Result<String> {
    // Replaying a checkpoint with an existing secret needs no config write.
    if let Some(secret) =
        load_stored_config_read_only()?.and_then(|config| config.compaction_secret)
    {
        return Ok(secret);
    }
    let mut secret = None;
    mutate_stored_config(|config| {
        if config.compaction_secret.is_none() {
            let mut bytes = [0_u8; 32];
            ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
                .map_err(|_| anyhow!("generate compaction secret"))?;
            config.compaction_secret =
                Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes));
        }
        secret = config.compaction_secret.clone();
        Ok(())
    })?;
    secret.ok_or_else(|| anyhow!("compaction secret was not persisted"))
}

/// Returns the key only when this call generated and persisted it.
pub fn ensure_gateway_api_key() -> anyhow::Result<Option<String>> {
    let mut generated = None;
    mutate_stored_config(|config| {
        if config.gateway_api_key.is_none() {
            let key = crate::gateway_access::generate_gateway_api_key()?;
            config.gateway_api_key = Some(key.clone());
            generated = Some(key);
        }
        Ok(())
    })?;
    Ok(generated)
}

pub fn ensure_gateway_client_key_at_path(
    path: &std::path::Path,
    client: crate::gateway_access::GatewayClient,
) -> anyhow::Result<String> {
    let mut client_key = None;
    mutate_stored_config_at_path(path, |config| {
        let stored_key = config.gateway_client_keys.get_mut(client.clone());
        if stored_key.is_none() {
            *stored_key = Some(crate::gateway_access::generate_client_key(client.clone())?);
        }
        client_key.clone_from(stored_key);
        Ok(())
    })?;
    client_key.ok_or_else(|| anyhow!("gateway client key was not persisted"))
}

pub fn ensure_gateway_client_key(
    client: crate::gateway_access::GatewayClient,
) -> anyhow::Result<String> {
    ensure_gateway_client_key_at_path(&stored_config_path(), client)
}

pub fn gateway_client_key_exists_at_path(
    path: &std::path::Path,
    client: crate::gateway_access::GatewayClient,
) -> anyhow::Result<bool> {
    Ok(load_stored_config_from_path(path)?
        .and_then(|config| config.gateway_client_keys.get(client).map(str::to_owned))
        .is_some())
}

pub fn gateway_client_key_exists(
    client: crate::gateway_access::GatewayClient,
) -> anyhow::Result<bool> {
    gateway_client_key_exists_at_path(&stored_config_path(), client)
}

pub fn revoke_gateway_client_key_at_path(
    path: &std::path::Path,
    client: crate::gateway_access::GatewayClient,
) -> anyhow::Result<()> {
    mutate_stored_config_at_path(path, |config| {
        config.gateway_client_keys.revoke(client.clone());
        Ok(())
    })
}

pub fn revoke_gateway_client_key(
    client: crate::gateway_access::GatewayClient,
) -> anyhow::Result<()> {
    revoke_gateway_client_key_at_path(&stored_config_path(), client)
}
pub fn stored_config_path() -> PathBuf {
    crate::platform::mixin_config_path()
}
pub fn load_stored_config() -> anyhow::Result<Option<StoredGatewayConfig>> {
    load_stored_config_from_path(&stored_config_path())
}

/// Load the stored configuration without taking the writer lock.
///
/// Reporting hooks run inside client sandboxes (DSH `workspace-write`, for
/// example) that deny creating the lock file and re-restricting the state
/// directory. Reads stay safe because writers replace the configuration
/// atomically.
pub fn load_stored_config_read_only() -> anyhow::Result<Option<StoredGatewayConfig>> {
    load_stored_config_from_path_unlocked(&stored_config_path())
}
pub fn load_stored_config_from_path(
    path: &std::path::Path,
) -> anyhow::Result<Option<StoredGatewayConfig>> {
    if !path.exists() {
        return Ok(None);
    }
    let _lock = lock_stored_config(path, LockPurpose::Read)?;
    load_stored_config_from_path_unlocked(path)
}

/// Read without taking the writer lock and without writing anything.
///
/// Writers replace the configuration atomically, so a lock-free read never sees
/// a partial file. Read paths must not create `{file}.lock` or upgrade content.
pub(crate) fn load_stored_config_from_path_unlocked(
    path: &std::path::Path,
) -> anyhow::Result<Option<StoredGatewayConfig>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let (plaintext, _encrypted) = decrypt_config_if_needed(path, &raw)?;
    let text = std::str::from_utf8(&plaintext)
        .map_err(|error| ReasonedError {
            reason: ErrorReason::InvalidConfiguration,
            message: error.to_string(),
            diagnostic: Some(format!(
                "gateway configuration encoding=UTF-8 byte_offset={}",
                error.valid_up_to()
            )),
        })
        .with_context(|| format!("decode {} as UTF-8", path.display()))?;
    let stored_version = super::migration::stored_config_version(text);
    let mut parsed =
        parse_stored_config(text).with_context(|| format!("parse {}", path.display()))?;
    if stored_version == Some(2) {
        // Version 2 named OpenAI accounts predate bindings. Their login is read
        // next to this configuration file, never from the process-wide path.
        crate::provider::backfill_named_openai_bindings(&mut parsed.providers, path);
    }
    // Reconcile the passive Codex primary account in memory so every reader
    // sees the same state. Reading never writes, encrypts or upgrades anything.
    let _ = super::apply_default_account_projection(&mut parsed, path)?;
    Ok(Some(parsed))
}
/// Persist passive Codex primary account changes when a stored configuration
/// already exists.
///
/// Returns `Ok(true)` when the stored file changed and was saved. When no
/// configuration file exists yet, returns `Ok(false)` without creating one.
pub fn reconcile_stored_codex_primary() -> anyhow::Result<bool> {
    let path = stored_config_path();
    if !path.exists() {
        return Ok(false);
    }
    let _lock = lock_stored_config(&path, LockPurpose::Write)?;
    // Re-check inside the write lock in case the config was removed concurrently.
    if !path.exists() {
        return Ok(false);
    }
    let raw = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    let (plaintext, _encrypted) = decrypt_config_if_needed(&path, &raw)?;
    let text = std::str::from_utf8(&plaintext)
        .map_err(|error| ReasonedError {
            reason: ErrorReason::InvalidConfiguration,
            message: error.to_string(),
            diagnostic: Some(format!(
                "gateway configuration encoding=UTF-8 byte_offset={}",
                error.valid_up_to()
            )),
        })
        .with_context(|| format!("decode {} as UTF-8", path.display()))?;
    let stored_version = super::migration::stored_config_version(text);
    let mut parsed =
        parse_stored_config(text).with_context(|| format!("parse {}", path.display()))?;
    if stored_version == Some(2) {
        crate::provider::backfill_named_openai_bindings(&mut parsed.providers, &path);
    }
    let changed = super::apply_default_account_projection(&mut parsed, &path)?;
    if !changed {
        return Ok(false);
    }
    // If Codex signed out and an enabled failover route only targeted
    // `official:*`, disable that route so saving the sign-out succeeds cleanly.
    if let Ok(providers) = ProviderRegistry::new(parsed.providers.clone()) {
        let default = super::stored_default_openai_provider(&parsed);
        let unavailable: Vec<String> = parsed
            .failover_routes
            .iter()
            .filter(|route| !parsed.disabled_routes.contains(&route.entry_model()))
            .filter(|route| {
                validate_failover_model_references(std::slice::from_ref(route), &providers, default)
                    .is_err()
            })
            .map(super::FailoverRoute::entry_model)
            .collect();
        for model in unavailable {
            if !parsed.disabled_routes.contains(&model) {
                parsed.disabled_routes.push(model);
            }
        }
    }
    save_stored_config_to_path_unlocked(&path, &parsed)?;
    Ok(true)
}

pub fn save_stored_config(config: &StoredGatewayConfig) -> anyhow::Result<PathBuf> {
    let path = stored_config_path();
    save_stored_config_to_path(&path, config)?;
    Ok(path)
}
pub fn mutate_stored_config<T>(
    mutation: impl FnOnce(&mut StoredGatewayConfig) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    mutate_stored_config_at_path(&stored_config_path(), mutation)
}
pub fn mutate_stored_config_at_path<T>(
    path: &std::path::Path,
    mutation: impl FnOnce(&mut StoredGatewayConfig) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let _lock = lock_stored_config(path, LockPurpose::Write)?;
    let mut config = match load_stored_config_from_path_unlocked(path)? {
        Some(config) => config,
        None => super::initial_stored_config_at(path)?,
    };
    let result = mutation(&mut config)?;
    save_stored_config_to_path_unlocked(path, &config)?;
    Ok(result)
}

pub(crate) enum CommitStepError {
    BeforeCommit(anyhow::Error),
    AfterCommit(anyhow::Error),
}

/// Mutates and saves the stored configuration, then runs `after_save` while
/// still holding the configuration write lock. A validation or save error
/// returns `BeforeCommit` without running `after_save`.
pub(crate) fn mutate_stored_config_and_then<T>(
    mutation: impl FnOnce(&mut StoredGatewayConfig) -> anyhow::Result<T>,
    after_save: impl FnOnce(&T) -> anyhow::Result<()>,
) -> Result<T, CommitStepError> {
    let path = stored_config_path();
    let _lock =
        lock_stored_config(&path, LockPurpose::Write).map_err(CommitStepError::BeforeCommit)?;
    let mut config = match load_stored_config_from_path_unlocked(&path)
        .map_err(CommitStepError::BeforeCommit)?
    {
        Some(config) => config,
        None => super::initial_stored_config_at(&path).map_err(CommitStepError::BeforeCommit)?,
    };
    let result = mutation(&mut config).map_err(CommitStepError::BeforeCommit)?;
    save_stored_config_to_path_unlocked(&path, &config).map_err(CommitStepError::BeforeCommit)?;
    after_save(&result).map_err(CommitStepError::AfterCommit)?;
    Ok(result)
}

/// Credential bytes to publish together with a provider change.
#[allow(dead_code)] // Consumed by the provider control plane.
pub(crate) struct PendingOAuthWrite {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

/// Commit a provider change and the login it binds in one step.
///
/// The configuration lock is taken first, then the login lock, and the
/// replacement login is only read after `mutation` validates the fresh
/// configuration. A failure in either write restores the login that was in use,
/// so a rejected authorization can never leave the provider bound to a login
/// that was never saved.
#[allow(dead_code)] // Consumed by the provider control plane.
pub(crate) fn mutate_stored_config_with_credential<T>(
    credential: PendingOAuthWrite,
    mutation: impl FnOnce(&mut StoredGatewayConfig) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    mutate_stored_config_with_credential_and_then(credential, mutation, |_| Ok(())).map_err(
        |error| match error {
            CommitStepError::BeforeCommit(source) | CommitStepError::AfterCommit(source) => source,
        },
    )
}

/// Same as `mutate_stored_config_with_credential`, plus a post-save hook that
/// runs after both files commit while still holding the configuration write
/// lock.
#[allow(dead_code)] // Consumed by the provider control plane.
pub(crate) fn mutate_stored_config_with_credential_and_then<T>(
    credential: PendingOAuthWrite,
    mutation: impl FnOnce(&mut StoredGatewayConfig) -> anyhow::Result<T>,
    after_save: impl FnOnce(&T) -> anyhow::Result<()>,
) -> Result<T, CommitStepError> {
    if credential.path == crate::platform::oauth::codex_auth_path() {
        return Err(CommitStepError::BeforeCommit(anyhow!(
            "refusing to overwrite the external Codex login; it belongs to the Codex CLI"
        )));
    }
    let path = stored_config_path();
    let _lock =
        lock_stored_config(&path, LockPurpose::Write).map_err(CommitStepError::BeforeCommit)?;
    let _login_lock = crate::platform::oauth::lock_oauth(&credential.path)
        .map_err(CommitStepError::BeforeCommit)?;
    let mut config = match load_stored_config_from_path_unlocked(&path)
        .map_err(CommitStepError::BeforeCommit)?
    {
        Some(config) => config,
        None => super::initial_stored_config_at(&path).map_err(CommitStepError::BeforeCommit)?,
    };
    let result = mutation(&mut config).map_err(CommitStepError::BeforeCommit)?;
    // Every older config needs its rollback file before the login changes.
    write_migration_snapshot_if_needed(&path).map_err(CommitStepError::BeforeCommit)?;
    // Read the login only after the mutation validated: the caller cannot hand
    // in a stale copy of what is on disk.
    let previous = read_login_snapshot(&credential.path).map_err(CommitStepError::BeforeCommit)?;
    if let Err(error) = crate::platform::oauth::save_oauth(&credential.path, &credential.bytes) {
        return Err(CommitStepError::BeforeCommit(
            match restore_login(&credential.path, previous.as_deref()) {
                Ok(()) => error,
                Err(rollback) => {
                    anyhow!("{error:#}; the previous login could not be restored: {rollback:#}")
                }
            },
        ));
    }
    if let Err(error) = save_stored_config_to_path_unlocked(&path, &config) {
        return Err(CommitStepError::BeforeCommit(
            match restore_login(&credential.path, previous.as_deref()) {
                Ok(()) => error,
                Err(rollback) => anyhow!(
                    "{error:#}; the provider change failed and the previous login could not be restored: {rollback:#}"
                ),
            },
        ));
    }
    after_save(&result).map_err(CommitStepError::AfterCommit)?;
    Ok(result)
}

#[allow(dead_code)] // Used by mutate_stored_config_with_credential.
fn read_login_snapshot(path: &std::path::Path) -> anyhow::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error)
            .with_context(|| format!("read the login being replaced at {}", path.display())),
    }
}

#[allow(dead_code)] // Used by mutate_stored_config_with_credential.
fn restore_login(path: &std::path::Path, previous: Option<&[u8]>) -> anyhow::Result<()> {
    match previous {
        Some(bytes) => crate::platform::oauth::save_oauth(path, bytes),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
        },
    }
}
/// Snapshot an older configuration before the first write replaces it with the
/// current version, in the same writer lock as the replacement.
///
/// The snapshot is the original file itself when it was already encrypted (the
/// same key decrypts both), or the plaintext wrapped by `encrypt_config`, so a
/// rollback is a plain file restore. Version 1 keeps its original filename
/// convention and uses the same private, no-clobber publication as later versions.
fn write_migration_snapshot_if_needed(path: &std::path::Path) -> anyhow::Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    // Neither the decoder nor the old schema's errors may quote private
    // document values in the CLI's error chain.
    let invalid = || {
        anyhow!(
            "existing configuration {} is unreadable or unsupported; move it aside before retrying",
            path.display()
        )
    };
    let (plaintext, encrypted) = decrypt_config_if_needed(path, &raw).map_err(|_| invalid())?;
    let text = std::str::from_utf8(&plaintext).map_err(|_| invalid())?;
    let stored_version = super::migration::stored_config_version(text);
    if stored_version == Some(CONFIG_VERSION) {
        return Ok(());
    }
    // An absent version only denotes v1 when the document matches its schema.
    // Import and direct saves may reach this point without loading the old file.
    parse_stored_config(text).map_err(|_| invalid())?;
    let snapshot_path = if stored_version.is_none() {
        path.with_added_extension("v1.backup")
    } else {
        path.with_added_extension(format!("v{CONFIG_VERSION}-migration.backup"))
    };
    let sync_snapshot = |reused: Option<&fs::File>| {
        crate::platform::sync_published_file(&snapshot_path, reused).with_context(|| {
            format!(
                "sync published migration snapshot {}",
                snapshot_path.display()
            )
        })
    };
    let reuse_snapshot = || {
        let verified = verify_migration_snapshot(&snapshot_path, path, &plaintext)?;
        sync_snapshot(Some(&verified))
    };
    if snapshot_path.try_exists()? || snapshot_path.is_symlink() {
        return reuse_snapshot();
    }
    let content = if encrypted {
        raw
    } else {
        // Keep the rollback file encrypted like the configuration it replaces.
        encrypt_config(path, plaintext.clone())?
    };
    let directory = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let mut temporary = tempfile::Builder::new()
        .prefix(".config-snapshot.")
        .tempfile_in(directory)
        .with_context(|| format!("create migration snapshot in {}", directory.display()))?;
    set_private_file_permissions(temporary.path())?;
    temporary
        .write_all(&content)
        .context("write migration snapshot")?;
    temporary
        .as_file()
        .sync_all()
        .context("sync migration snapshot")?;
    // `persist_noclobber` never replaces a snapshot that already exists.
    match temporary.persist_noclobber(&snapshot_path) {
        Ok(_) => sync_snapshot(None),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => reuse_snapshot(),
        Err(error) => Err(error.error)
            .with_context(|| format!("create migration snapshot {}", snapshot_path.display())),
    }
}

/// Keep the verified file open so the sync targets the same contents.
fn verify_migration_snapshot(
    snapshot_path: &std::path::Path,
    config_path: &std::path::Path,
    expected_plaintext: &[u8],
) -> anyhow::Result<fs::File> {
    anyhow::ensure!(
        fs::symlink_metadata(snapshot_path)?.is_file(),
        "migration snapshot {} must be a regular file; move it aside before upgrading",
        snapshot_path.display()
    );
    let mut file = fs::File::open(snapshot_path)
        .with_context(|| format!("open migration snapshot {}", snapshot_path.display()))?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)
        .with_context(|| format!("read migration snapshot {}", snapshot_path.display()))?;
    let (plaintext, encrypted) = decrypt_config_if_needed(config_path, &raw).map_err(|_| {
        anyhow!(
            "cannot read migration snapshot {}; move it aside before upgrading",
            snapshot_path.display()
        )
    })?;
    if !encrypted {
        anyhow::bail!(
            "migration snapshot {} is not encrypted; move it aside before upgrading",
            snapshot_path.display()
        );
    }
    // Match every original byte, including the version and any unknown fields.
    if plaintext != expected_plaintext {
        anyhow::bail!(
            "migration snapshot {} does not hold the configuration being replaced; move it aside before upgrading",
            snapshot_path.display()
        );
    }
    Ok(file)
}

pub fn save_stored_config_to_path(
    path: &std::path::Path,
    config: &StoredGatewayConfig,
) -> anyhow::Result<()> {
    let _lock = lock_stored_config(path, LockPurpose::Write)?;
    save_stored_config_to_path_unlocked(path, config)
}
fn save_stored_config_to_path_unlocked(
    path: &std::path::Path,
    config: &StoredGatewayConfig,
) -> anyhow::Result<()> {
    ensure_config_version(config.config_version)?;
    crate::provider::validate_default_openai_account(
        &config.providers,
        config.default_openai_account.as_ref(),
    )?;
    super::validate_cors_origins(&config.cors_allowed_origins)?;
    let providers = ProviderRegistry::new(config.providers.clone())?;
    validate_fusion_profiles(&config.fusion_profiles)?;
    // A disabled route keeps its configuration even when an upstream model
    // disappears. Model discovery disables routes that cannot run; a failover
    // route with any available member can remain enabled.
    let enabled_fusion_profiles = config
        .fusion_profiles
        .iter()
        .filter(|profile| !config.disabled_routes.contains(&profile.model_slug()))
        .cloned()
        .collect::<Vec<_>>();
    validate_fusion_model_references(
        &enabled_fusion_profiles,
        &providers,
        super::stored_default_openai_provider(config),
    )?;
    validate_failover_routes(&config.failover_routes)?;
    let enabled_failover_routes = config
        .failover_routes
        .iter()
        .filter(|route| !config.disabled_routes.contains(&route.entry_model()))
        .cloned()
        .collect::<Vec<_>>();
    validate_failover_model_references(
        &enabled_failover_routes,
        &providers,
        super::stored_default_openai_provider(config),
    )?;
    if let Some(id) = config
        .failover_routes
        .iter()
        .filter_map(|route| route.id.as_deref())
        .find(|id| {
            config
                .fusion_profiles
                .iter()
                .any(|profile| profile.id == *id)
        })
    {
        anyhow::bail!("route id {id} is used by more than one route");
    }
    write_migration_snapshot_if_needed(path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("invalid config filename: {}", path.display()))?;
    let temporary_path =
        path.with_file_name(format!("{file_name}.tmp.{}", uuid::Uuid::new_v4().simple()));
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary_path)
        .with_context(|| format!("open {}", temporary_path.display()))?;
    set_private_file_permissions(&temporary_path)?;
    let plaintext = serde_json::to_vec_pretty(config)?;
    let content = encrypt_config(path, plaintext)?;
    file.write_all(&content)
        .with_context(|| format!("write {}", temporary_path.display()))?;
    file.write_all(b"\n")
        .with_context(|| format!("write {}", temporary_path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", temporary_path.display()))?;
    drop(file);
    if let Err(error) = fs::rename(&temporary_path, path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error).with_context(|| format!("replace {}", path.display()));
    }
    if let Err(error) = super::devices::history::remove_inactive_keys(path, config) {
        // Publication has already committed. Keep the saved configuration
        // authoritative, and let the history sweep retry the disk cleanup.
        tracing::warn!(%error, "remove revoked gateway key history after saving configuration");
    }
    Ok(())
}

pub fn export_stored_config(path: &std::path::Path) -> anyhow::Result<()> {
    export_stored_config_from_path(&stored_config_path(), path)
}

/// Resolve the containing directory even for names not created yet. Exporting
/// a plaintext config must not turn its future key or snapshot into a backup.
fn backup_path_identity(path: &std::path::Path) -> anyhow::Result<PathBuf> {
    let resolved = match path.canonicalize() {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = path
                .parent()
                .context("missing configuration backup parent")?;
            parent.canonicalize()?.join(
                path.file_name()
                    .context("missing configuration backup filename")?,
            )
        }
        Err(error) => return Err(error).with_context(|| format!("resolve {}", path.display())),
    };
    // A missing leaf has no on-disk spelling to resolve on a case-insensitive
    // volume. Reserve ASCII case variants in this directory only.
    let leaf = resolved
        .file_name()
        .context("missing configuration backup filename")?;
    Ok(resolved.with_file_name(leaf.to_ascii_lowercase()))
}

fn export_stored_config_from_path(
    stored_path: &std::path::Path,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    let stored_path = std::path::absolute(stored_path)?;
    let path = std::path::absolute(path)?;
    let mut config = load_stored_config_from_path(&stored_path)?
        .ok_or_else(|| ErrorReason::SetupRequired.error("provider configuration is missing"))?;
    // A persisted listener is machine-local runtime state. Let the target host
    // ask the OS for an available port instead of importing a likely collision.
    config.gateway_bind = None;
    // Apply the import limits before replacing someone's last usable backup.
    anyhow::ensure!(
        !config.providers.is_empty(),
        "configuration backup has no providers; add a provider before exporting"
    );
    let json = serde_json::to_vec_pretty(&config)?;
    let encoded_len =
        base64::encoded_len(json.len(), true).context("configuration backup length overflow")?;
    // The importer counts the trailing newline as part of the file.
    anyhow::ensure!(
        (encoded_len as u64) < MAX_CONFIG_BACKUP_BYTES,
        "configuration backup exceeds {MAX_CONFIG_BACKUP_BYTES} bytes"
    );
    let content = base64::engine::general_purpose::STANDARD.encode(json);
    let parent = path
        .parent()
        .context("missing configuration backup parent")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("invalid backup filename: {}", path.display()))?;
    // Publish in the same directory we checked, including when a directory
    // link or '..' in the requested path points back to the active state.
    let path = parent.canonicalize()?.join(file_name);
    let destination = backup_path_identity(&path)?;
    let protected = [
        stored_path.clone(),
        config_key_path(&stored_path)?,
        stored_path.with_added_extension("lock"),
        stored_path.with_added_extension("v1.backup"),
    ];
    let snapshots = (2..=CONFIG_VERSION)
        .map(|version| stored_path.with_added_extension(format!("v{version}-migration.backup")));
    for file in protected.into_iter().chain(snapshots) {
        anyhow::ensure!(
            destination != backup_path_identity(&file)?,
            "configuration backup cannot replace the config, its key, lock or rollback snapshots; choose a different path"
        );
    }
    let temporary_path =
        path.with_file_name(format!("{file_name}.tmp.{}", uuid::Uuid::new_v4().simple()));
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary_path)
        .with_context(|| format!("open configuration backup {}", temporary_path.display()))?;
    set_private_file_permissions(&temporary_path)?;
    file.write_all(content.as_bytes())
        .with_context(|| format!("write configuration backup {}", temporary_path.display()))?;
    file.write_all(b"\n")
        .with_context(|| format!("write configuration backup {}", temporary_path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync configuration backup {}", temporary_path.display()))?;
    drop(file);
    if let Err(error) = fs::rename(&temporary_path, &path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error).with_context(|| format!("replace {}", path.display()));
    }
    Ok(())
}

pub fn import_stored_config(path: &std::path::Path) -> anyhow::Result<PathBuf> {
    let stored_path = stored_config_path();
    import_stored_config_to_path(path, &stored_path)?;
    Ok(stored_path)
}

fn import_stored_config_to_path(
    path: &std::path::Path,
    stored_path: &std::path::Path,
) -> anyhow::Result<()> {
    let path = std::path::absolute(path)?;
    let stored_path = std::path::absolute(stored_path)?;
    anyhow::ensure!(
        path != stored_path && path != config_key_path(&stored_path)?,
        "configuration backup must be separate from the encrypted config and its key"
    );
    let metadata = fs::metadata(&path)
        .with_context(|| format!("read configuration backup metadata {}", path.display()))?;
    anyhow::ensure!(
        metadata.is_file(),
        "configuration backup is not a file: {}",
        path.display()
    );
    anyhow::ensure!(
        metadata.len() <= MAX_CONFIG_BACKUP_BYTES,
        "configuration backup exceeds {MAX_CONFIG_BACKUP_BYTES} bytes"
    );
    let encoded = fs::read_to_string(&path)
        .with_context(|| format!("read configuration backup {}", path.display()))?;
    anyhow::ensure!(!encoded.trim().is_empty(), "configuration backup is empty");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .context("decode Base64 configuration backup")?;
    let text = std::str::from_utf8(&decoded)
        .map_err(|error| ReasonedError {
            reason: ErrorReason::InvalidConfiguration,
            message: error.to_string(),
            diagnostic: Some(format!(
                "configuration backup encoding=UTF-8 byte_offset={}",
                error.valid_up_to()
            )),
        })
        .context("decode configuration backup as UTF-8")?;
    let config = parse_stored_config(text).context("parse configuration backup")?;
    anyhow::ensure!(
        !config.providers.is_empty(),
        "configuration backup has no providers"
    );
    let _lock = lock_stored_config(&stored_path, LockPurpose::Write)?;
    check_import_target(&stored_path).with_context(|| {
        format!(
            "existing configuration {} was left unchanged; check it with a compatible Mixin or move it aside before retrying the import",
            stored_path.display()
        )
    })?;
    save_stored_config_to_path_unlocked(&stored_path, &config)
}

// Check the actual document under the writer lock. Local account discovery
// and login projection are unrelated to whether it is safe to replace.
fn check_import_target(path: &std::path::Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(metadata) => anyhow::ensure!(
            metadata.is_file(),
            "the import destination must be a regular file"
        ),
    }
    let raw = fs::read(path)?;
    // The envelope, legacy enum validators and serde can all quote private
    // document values. Only report the failing stage to either CLI renderer.
    let (plaintext, _) = decrypt_config_if_needed(path, &raw)
        .map_err(|_| anyhow!("cannot decrypt existing configuration; check its matching key"))?;
    let text = std::str::from_utf8(&plaintext).context("decode existing configuration as UTF-8")?;
    parse_stored_config(text)
        .map_err(|_| anyhow!("invalid or unsupported existing configuration"))?;
    Ok(())
}

fn config_key_path(path: &std::path::Path) -> anyhow::Result<PathBuf> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("invalid config filename: {}", path.display()))?;
    Ok(path.with_file_name(format!("{file_name}.key")))
}

pub(super) fn load_or_create_config_key(
    path: &std::path::Path,
) -> anyhow::Result<[u8; CONFIG_KEY_BYTES]> {
    let key_path = config_key_path(path)?;
    if key_path.exists() {
        return load_config_key(&key_path);
    }
    let mut key = [0_u8; CONFIG_KEY_BYTES];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut key)
        .map_err(|_| anyhow!("generate config encryption key"))?;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&key_path)
        .with_context(|| format!("create config encryption key {}", key_path.display()))?;
    set_private_file_permissions(&key_path)?;
    file.write_all(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(key)
            .as_bytes(),
    )
    .with_context(|| format!("write config encryption key {}", key_path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync config encryption key {}", key_path.display()))?;
    Ok(key)
}

fn load_config_key(key_path: &std::path::Path) -> anyhow::Result<[u8; CONFIG_KEY_BYTES]> {
    let encoded = fs::read_to_string(key_path)
        .with_context(|| format!("read config encryption key {}", key_path.display()))?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded.trim())
        .context("decode config encryption key")?;
    decoded
        .try_into()
        .map_err(|_| anyhow!("config encryption key must contain 32 bytes"))
}

fn encrypt_config(path: &std::path::Path, mut ciphertext: Vec<u8>) -> anyhow::Result<Vec<u8>> {
    let key = load_or_create_config_key(path)?;
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, &key).map_err(|_| anyhow!("create config encryption key"))?,
    );
    let mut nonce = [0_u8; CONFIG_NONCE_BYTES];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce)
        .map_err(|_| anyhow!("generate config encryption nonce"))?;
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::empty(),
        &mut ciphertext,
    )
    .map_err(|_| anyhow!("encrypt configuration"))?;
    serde_json::to_vec_pretty(&EncryptedConfig {
        encryption: CONFIG_ENCRYPTION.to_owned(),
        nonce: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(nonce),
        ciphertext: base64::engine::general_purpose::STANDARD.encode(ciphertext),
    })
    .context("serialize encrypted configuration")
}

fn decrypt_config_if_needed(path: &std::path::Path, raw: &[u8]) -> anyhow::Result<(Vec<u8>, bool)> {
    let Ok(envelope) = serde_json::from_slice::<EncryptedConfig>(raw) else {
        return Ok((raw.to_vec(), false));
    };
    anyhow::ensure!(
        envelope.encryption == CONFIG_ENCRYPTION,
        "unsupported config encryption"
    );
    let nonce: [u8; CONFIG_NONCE_BYTES] = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(envelope.nonce)
        .context("decode config encryption nonce")?
        .try_into()
        .map_err(|_| anyhow!("config encryption nonce must contain 12 bytes"))?;
    let mut ciphertext = base64::engine::general_purpose::STANDARD
        .decode(envelope.ciphertext)
        .context("decode encrypted configuration")?;
    let key_path = config_key_path(path)?;
    anyhow::ensure!(
        key_path.exists(),
        "config encryption key is missing: {}",
        key_path.display()
    );
    let key = load_config_key(&key_path)?;
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, &key).map_err(|_| anyhow!("create config decryption key"))?,
    );
    let plaintext = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::empty(),
            &mut ciphertext,
        )
        .map_err(|_| {
            anyhow!("decrypt configuration; the config key is missing or does not match")
        })?;
    let plaintext_len = plaintext.len();
    ciphertext.truncate(plaintext_len);
    Ok((ciphertext, true))
}
/// Reads only need the lock. A private directory DACL is inheritable, so
/// Windows expands it to every existing descendant; the state directory also
/// holds DUCX client homes whose sandbox accounts own their ACEs. Rewriting it
/// on each config read walks hundreds of thousands of session files and strips
/// those ACEs. Writes harden only the lock file and the config files.
#[derive(Clone, Copy)]
pub(super) enum LockPurpose {
    Read,
    Write,
}

/// Pin the selected state through a local write, including client reference
/// changes that outlive the config.json lock. Explicit portable paths are
/// independent of the persisted selection. Never hold this across a restart.
pub fn lock_state_for_write() -> anyhow::Result<Option<fs::File>> {
    let service = std::env::var_os("CODEX_MIXIN_SERVICE_LOCATION");
    if service.is_none()
        && ["CODEX_GATEWAY_CONFIG", "CODEX_MIXIN_HOME"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|p| !p.is_empty()))
    {
        return Ok(None);
    }
    let location = match &service {
        Some(path) => PathBuf::from(path),
        None => crate::platform::mixin_location_file()?,
    };
    let parent = location.parent().context("missing location parent")?;
    if !parent.try_exists()? {
        crate::platform::ensure_owner_only_dir(parent)?;
    }
    let publication = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(location.with_extension("publish-lock"))?;
    FileExt::try_lock_shared(&publication)
        .context("state relocation in progress; retry the command")?;
    anyhow::ensure!(
        !location.with_extension("pending").try_exists()?,
        "state relocation pending; retry the command"
    );
    if service.is_some() {
        crate::platform::load_mixin_location(false)?;
    } else {
        let selected = match fs::read(location) {
            Ok(bytes) => {
                let root = serde_json::from_slice::<PathBuf>(&bytes)?;
                anyhow::ensure!(
                    root.is_absolute() && root.join(".mixin-state").is_file(),
                    "saved state volume is offline"
                );
                root
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                crate::platform::default_mixin_home()
            }
            Err(e) => return Err(e.into()),
        };
        anyhow::ensure!(
            stored_config_path() == selected.join("config.json"),
            "the Mixin state directory changed while waiting for the configuration lock; retry the command"
        );
    }
    Ok(Some(publication))
}

pub(super) fn lock_stored_config(
    path: &std::path::Path,
    purpose: LockPurpose,
) -> anyhow::Result<(fs::File, Option<fs::File>)> {
    let publication = if matches!(purpose, LockPurpose::Write) && path == stored_config_path() {
        lock_state_for_write()?
    } else {
        None
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("invalid config filename: {}", path.display()))?;
    let lock_path = path.with_file_name(format!("{file_name}.lock"));
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    if matches!(purpose, LockPurpose::Write) {
        set_private_file_permissions(&lock_path)?;
    }
    FileExt::lock_exclusive(&lock).with_context(|| format!("lock {}", lock_path.display()))?;
    Ok((lock, publication))
}
fn set_private_file_permissions(path: &std::path::Path) -> anyhow::Result<()> {
    crate::platform::restrict_owner_only_file(path)
        .with_context(|| format!("restrict permissions for {}", path.display()))
}
