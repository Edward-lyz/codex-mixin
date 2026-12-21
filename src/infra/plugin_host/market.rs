use std::fs;
use std::io::Read;
use std::path::{Component, Path};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, anyhow, ensure};
use flate2::bufread::GzDecoder;
use ring::digest::{Context as DigestContext, SHA256};

use crate::platform::{ensure_owner_only_dir, write_owner_only};
use crate::plugin::{MANIFEST_FILE_NAME, MarketIndex, PluginManifest};

pub const DEFAULT_MARKET_URL: &str =
    "https://raw.githubusercontent.com/Edward-lyz/codex-mixin-plugins/main/market.json";
const MARKET_URL_ENV: &str = "CODEX_MIXIN_PLUGIN_MARKET_URL";
const MAX_MARKET_BYTES: usize = 2 * 1024 * 1024;
pub(super) const MAX_ARCHIVE_BYTES: usize = 16 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 32 * 1024 * 1024;
const MAX_EXTRACTED_FILES: usize = 512;
// A strict external archive also bounds decompressed tar headers and metadata.
const MAX_TAR_BYTES: u64 = MAX_EXTRACTED_BYTES + 2 * 1024 * 1024;
const MAX_ARCHIVE_PATH_BYTES: usize = 4096;

fn market_client() -> anyhow::Result<&'static reqwest::Client> {
    static HTTP: LazyLock<Result<reqwest::Client, reqwest::Error>> = LazyLock::new(|| {
        crate::platform::proxy::auto_proxy(reqwest::Client::builder())
            .timeout(Duration::from_secs(15))
            .build()
    });
    HTTP.as_ref()
        .map_err(|error| anyhow!("create plugin market client: {error}"))
}

pub fn market_url() -> anyhow::Result<String> {
    if let Ok(env_url) = std::env::var(MARKET_URL_ENV)
        && !env_url.trim().is_empty()
    {
        return validate_market_url(&env_url);
    }
    let configured = crate::config::load_stored_config_read_only()?
        .and_then(|config| config.plugin_market_url)
        .unwrap_or_else(|| DEFAULT_MARKET_URL.to_owned());
    validate_market_url(&configured)
}

pub fn set_market_url(value: &str) -> anyhow::Result<String> {
    let url = validate_market_url(value)?;
    crate::config::mutate_stored_config(|config| {
        config.plugin_market_url = Some(url.clone());
        Ok(())
    })?;
    Ok(url)
}

pub fn validate_market_url(value: &str) -> anyhow::Result<String> {
    let trimmed = value.trim();
    let parsed = reqwest::Url::parse(trimmed).context("plugin market URL must be a valid URL")?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some(),
        "plugin market URL must use http or https"
    );
    ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "plugin market URL must not include credentials"
    );
    ensure!(trimmed.len() <= 512, "plugin market URL is too long");
    Ok(trimmed.to_owned())
}

pub async fn fetch_market_index(url: &str) -> anyhow::Result<MarketIndex> {
    let validated = validate_market_url(url)?;
    let response = market_client()?
        .get(&validated)
        .send()
        .await
        .with_context(|| format!("fetch plugin market index from {validated}"))?
        .error_for_status()
        .with_context(|| format!("plugin market index returned an error: {validated}"))?;
    let bytes = read_bounded_response(response, MAX_MARKET_BYTES, "plugin market index").await?;
    let mut index: MarketIndex =
        serde_json::from_slice(&bytes).context("parse plugin market index JSON")?;
    ensure!(
        index.schema_version == 1,
        "unsupported plugin market schema_version: {}",
        index.schema_version
    );
    let mut ids = std::collections::BTreeSet::new();
    for entry in index.plugins.iter().chain(&index.negotiated_plugins) {
        ensure!(ids.insert(&entry.id), "duplicate plugin id in market index");
    }
    for mut entry in index.negotiated_plugins.drain(..) {
        ensure!(
            entry.negotiated.is_none() && entry.capability_upgrade.is_none(),
            "ambiguous negotiated-only market entry"
        );
        entry.negotiated_only = true;
        entry.negotiated = Some(crate::plugin::contract::MarketArtifact {
            version: entry.version.clone(),
            download_url: entry.download_url.clone(),
            sha256: entry.sha256.clone(),
        });
        index.plugins.push(entry);
    }
    for entry in &mut index.plugins {
        if let Some(upgrade) = entry.capability_upgrade.take() {
            let prior = entry
                .negotiated
                .as_ref()
                .context("missing negotiated compatibility artifact")?;
            ensure!(
                !upgrade.requires.is_empty()
                    && semver::Version::parse(&upgrade.artifact.version)?
                        > semver::Version::parse(&prior.version)?,
                "invalid market upgrade condition"
            );
            if upgrade
                .requires
                .iter()
                .all(|name| crate::plugin::negotiation::SUPPORTED.contains(&name.as_str()))
            {
                entry.negotiated = Some(upgrade.artifact);
            }
        }
    }
    Ok(index)
}

pub async fn download_and_extract_bundle(
    url: &str,
    expected_sha256: Option<&str>,
    staging_dir: &Path,
) -> anyhow::Result<PluginManifest> {
    let validated = validate_market_url(url)?;
    let response = market_client()?
        .get(&validated)
        .send()
        .await
        .with_context(|| format!("download plugin bundle from {validated}"))?
        .error_for_status()
        .with_context(|| format!("plugin bundle download failed: {validated}"))?;
    let owned = read_bounded_response(response, MAX_ARCHIVE_BYTES, "plugin archive").await?;
    if let Some(expected) = expected_sha256 {
        let actual = sha256_hex(&owned);
        ensure!(
            actual.eq_ignore_ascii_case(expected.trim()),
            "plugin bundle SHA-256 mismatch (expected {expected}, got {actual})"
        );
    }
    let target = staging_dir.to_path_buf();
    tokio::task::spawn_blocking(move || extract_tar_gz_safely(&owned, &target, false)).await?
}

pub(crate) async fn read_bounded_response(
    mut response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> anyhow::Result<Vec<u8>> {
    if let Some(content_len) = response.content_length() {
        ensure!(
            content_len <= max_bytes as u64,
            "{label} exceeds maximum allowed size ({max_bytes} bytes)"
        );
    }
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            out.len().saturating_add(chunk.len()) <= max_bytes,
            "{label} exceeds maximum allowed size ({max_bytes} bytes)"
        );
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub fn copy_local_plugin_dir(src_dir: &Path, staging_dir: &Path) -> anyhow::Result<PluginManifest> {
    ensure!(
        src_dir.is_dir(),
        "local plugin path does not exist or is not a directory: {}",
        src_dir.display()
    );
    ensure_owner_only_dir(staging_dir)?;
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    for entry in walkdir::WalkDir::new(src_dir).follow_links(false) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(src_dir)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        if rel
            .components()
            .any(|part| matches!(part, Component::Normal(name) if name == ".git" || name == "node_modules"))
        {
            continue;
        }
        ensure!(
            !entry.file_type().is_symlink(),
            "plugin directory must not contain symlinks: {}",
            rel.display()
        );
        validate_safe_rel_path(rel)?;
        let dst = staging_dir.join(rel);
        if entry.file_type().is_dir() {
            ensure_owner_only_dir(&dst)?;
            continue;
        }
        if entry.file_type().is_file() {
            file_count += 1;
            ensure!(
                file_count <= MAX_EXTRACTED_FILES,
                "plugin has too many files"
            );
            let data = fs::read(entry.path())?;
            total_bytes = total_bytes.saturating_add(data.len() as u64);
            ensure!(
                total_bytes <= MAX_EXTRACTED_BYTES,
                "plugin exceeds maximum unpacked size"
            );
            if let Some(parent) = dst.parent() {
                ensure_owner_only_dir(parent)?;
            }
            write_owner_only(&dst, &data)?;
        }
    }
    super::store::load_manifest(staging_dir)
}

pub(super) fn extract_tar_gz_safely(
    archive_bytes: &[u8],
    staging_dir: &Path,
    strict: bool,
) -> anyhow::Result<PluginManifest> {
    ensure_owner_only_dir(staging_dir)?;
    let decoder = GzDecoder::new(archive_bytes).take(if strict { MAX_TAR_BYTES } else { u64::MAX });
    let mut archive = tar::Archive::new(decoder);
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut paths = std::collections::BTreeSet::new();
    for entry_result in archive.entries().context("read plugin tar.gz entries")? {
        let mut entry = entry_result.context("read tar entry")?;
        let entry_type = entry.header().entry_type();
        if strict {
            ensure!(
                entry.path_bytes().len() <= MAX_ARCHIVE_PATH_BYTES,
                "plugin archive path is too long"
            );
        }
        ensure!(
            !entry_type.is_symlink() && !entry_type.is_hard_link(),
            "plugin archive must not contain symlinks or hard links"
        );
        let raw_path = entry.path().context("read tar entry path")?.into_owned();
        let clean_rel = strip_leading_dot(&raw_path);
        if clean_rel.as_os_str().is_empty() {
            continue;
        }
        validate_safe_rel_path(&clean_rel)?;
        if strict {
            let mut portable = Vec::new();
            for component in clean_rel.components() {
                let name = component
                    .as_os_str()
                    .to_str()
                    .context("plugin archive path must be UTF-8")?;
                ensure!(
                    crate::platform::is_portable_archive_component(name),
                    "plugin archive contains a nonportable path"
                );
                portable.push(name.to_lowercase());
            }
            ensure!(
                paths.len() < MAX_EXTRACTED_FILES * 2 && paths.insert(portable.join("/")),
                "duplicate or excessive plugin archive entries"
            );
            ensure!(
                entry_type.is_dir() || entry_type.is_file(),
                "unsupported plugin archive entry type"
            );
        }
        let dst = staging_dir.join(&clean_rel);
        if entry_type.is_dir() {
            ensure_owner_only_dir(&dst)?;
            continue;
        }
        if !entry_type.is_file() {
            continue;
        }
        file_count += 1;
        ensure!(
            file_count <= MAX_EXTRACTED_FILES,
            "plugin archive has too many files"
        );
        let mut buf = Vec::new();
        (&mut entry)
            .take((MAX_EXTRACTED_BYTES - total_bytes).saturating_add(1))
            .read_to_end(&mut buf)?;
        total_bytes = total_bytes.saturating_add(buf.len() as u64);
        ensure!(
            total_bytes <= MAX_EXTRACTED_BYTES,
            "plugin archive exceeds maximum unpacked size"
        );
        if let Some(parent) = dst.parent() {
            ensure_owner_only_dir(parent)?;
        }
        write_owner_only(&dst, &buf)?;
    }
    if strict {
        let mut decoder = archive.into_inner();
        // The tar reader stops at its end marker. Read the rest to verify the gzip footer.
        let mut padding = [0; 8192];
        loop {
            let bytes = decoder
                .read(&mut padding)
                .context("read plugin gzip footer")?;
            ensure!(
                decoder.limit() > 0,
                "plugin archive exceeds decompressed tar limit"
            );
            if bytes == 0 {
                break;
            }
            ensure!(
                padding[..bytes].iter().all(|byte| *byte == 0),
                "unexpected data after plugin archive"
            );
        }
        ensure!(
            decoder.into_inner().into_inner().is_empty(),
            "unexpected data after plugin gzip stream"
        );
    }
    // Support bundles with a single top-level wrapper directory.
    if !staging_dir.join(MANIFEST_FILE_NAME).is_file()
        && let Some(nested) = find_single_nested_manifest_dir(staging_dir)?
    {
        promote_nested_dir(&nested, staging_dir)?;
    }
    super::store::load_manifest(staging_dir)
}

fn find_single_nested_manifest_dir(
    staging_dir: &Path,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(staging_dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        } else {
            return Ok(None);
        }
    }
    if dirs.len() == 1 && dirs[0].join(MANIFEST_FILE_NAME).is_file() {
        Ok(Some(dirs.remove(0)))
    } else {
        Ok(None)
    }
}

fn promote_nested_dir(nested: &Path, staging_dir: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(nested)? {
        let entry = entry?;
        let target = staging_dir.join(entry.file_name());
        fs::rename(entry.path(), target)?;
    }
    fs::remove_dir(nested)?;
    Ok(())
}

fn strip_leading_dot(path: &Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        if !matches!(component, Component::CurDir) {
            out.push(component);
        }
    }
    out
}

fn validate_safe_rel_path(path: &Path) -> anyhow::Result<()> {
    ensure!(!path.is_absolute(), "archive entry must be relative");
    for component in path.components() {
        ensure!(
            matches!(component, Component::Normal(_)),
            "archive entry escapes destination directory: {}",
            path.display()
        );
    }
    Ok(())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut ctx = DigestContext::new(&SHA256);
    ctx.update(bytes);
    let digest = ctx.finish();
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}
