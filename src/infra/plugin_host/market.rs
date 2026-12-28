use std::fs;
use std::io::Read;
use std::path::{Component, Path};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, anyhow, ensure};
use base64::Engine as _;
use flate2::bufread::GzDecoder;
use percent_encoding::percent_decode_str;
use ring::digest::{Context as DigestContext, SHA256};
use serde::Deserialize;
use tracing::{debug, warn};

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

const DEFAULT_GITHUB_API_ORIGIN: &str = "https://api.github.com";
const GITHUB_API_ORIGIN_ENV: &str = "CODEX_MIXIN_PLUGIN_GITHUB_API_ORIGIN";
const GITHUB_API_USER_AGENT: &str = concat!("codex-mixin/", env!("CARGO_PKG_VERSION"));
const GITHUB_RAW_HOST: &str = "raw.githubusercontent.com";
const MAX_GITHUB_RETRY_AFTER_SECONDS: u64 = 30;

/// Base64 expands a file by 4/3; the JSON wrapper adds a small fixed overhead.
fn github_contents_response_limit(max_bytes: usize) -> usize {
    max_bytes
        .saturating_mul(4)
        .saturating_div(3)
        .saturating_add(64 * 1024)
}

#[derive(Clone, Copy)]
struct FetchTarget<'a> {
    label: &'a str,
    request: &'a str,
    status: &'a str,
}

const MARKET_INDEX: FetchTarget<'static> = FetchTarget {
    label: "plugin market index",
    request: "fetch plugin market index",
    status: "plugin market index returned an error",
};

const PLUGIN_ARCHIVE: FetchTarget<'static> = FetchTarget {
    label: "plugin archive",
    request: "download plugin bundle",
    status: "plugin bundle download failed",
};

struct RawGithubPath {
    owner: String,
    repository: String,
    reference: String,
    path: String,
}

#[derive(Clone, Copy)]
enum GithubApiResource<'a> {
    Contents,
    Blob(&'a str),
}

#[derive(Deserialize)]
struct GithubContents {
    #[serde(rename = "type")]
    kind: String,
    size: u64,
    sha: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    encoding: String,
}

fn market_client() -> anyhow::Result<&'static reqwest::Client> {
    static HTTP: LazyLock<Result<reqwest::Client, reqwest::Error>> = LazyLock::new(|| {
        crate::platform::proxy::auto_proxy(reqwest::Client::builder())
            .timeout(Duration::from_secs(15))
            .build()
    });
    HTTP.as_ref()
        .map_err(|error| anyhow!("create plugin market client: {error}"))
}

fn parse_raw_github_url(url: &str) -> Option<RawGithubPath> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if parsed.scheme() != "https"
        || parsed.host_str() != Some(GITHUB_RAW_HOST)
        || parsed.port().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let mut segments = parsed.path_segments()?;
    let owner = decode_segment(segments.next()?)?;
    let repository = decode_segment(segments.next()?)?;
    let reference = decode_segment(segments.next()?)?;
    let mut path = String::new();
    for segment in segments {
        let segment = decode_segment(segment)?;
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(&segment);
    }
    if !valid_github_segment(&owner)
        || !valid_github_segment(&repository)
        || !valid_reference(&reference)
        || path.is_empty()
        || path.split('/').any(|part| !valid_path_part(part))
    {
        return None;
    }
    Some(RawGithubPath {
        owner,
        repository,
        reference,
        path,
    })
}

fn decode_segment(segment: &str) -> Option<String> {
    percent_decode_str(segment)
        .decode_utf8()
        .ok()
        .map(std::borrow::Cow::into_owned)
}

fn valid_github_segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn valid_reference(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.len() <= 255
        && !value.contains(['/', '\\'])
        && !value.chars().any(char::is_control)
}

fn valid_path_part(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains(['/', '\\'])
        && !value.chars().any(char::is_control)
}

fn github_api_origin() -> anyhow::Result<reqwest::Url> {
    let raw = match std::env::var(GITHUB_API_ORIGIN_ENV) {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => DEFAULT_GITHUB_API_ORIGIN.to_owned(),
        Err(error) => return Err(error).context("plugin GitHub API origin must be UTF-8"),
    };
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty(),
        "plugin GitHub API origin must not be empty"
    );
    let url = reqwest::Url::parse(trimmed).context("invalid plugin GitHub API origin")?;
    ensure!(
        url.path() == "/" && url.query().is_none() && url.fragment().is_none(),
        "plugin GitHub API origin must be an origin without a path, query, or fragment"
    );
    ensure!(
        (url.scheme() == "https" || (url.scheme() == "http" && is_loopback(&url)))
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "plugin GitHub API origin requires HTTPS or numeric loopback HTTP without credentials"
    );
    ensure!(trimmed.len() <= 512, "plugin GitHub API origin is too long");
    Ok(url)
}

fn is_loopback(url: &reqwest::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

fn github_api_url(
    origin: &reqwest::Url,
    raw: &RawGithubPath,
    resource: GithubApiResource<'_>,
) -> anyhow::Result<reqwest::Url> {
    let mut url = origin.clone();
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow!("invalid plugin GitHub API origin"))?;
        segments.pop_if_empty();
        segments
            .push("repos")
            .push(&raw.owner)
            .push(&raw.repository);
        match resource {
            GithubApiResource::Contents => {
                segments.push("contents");
                for part in raw.path.split('/') {
                    segments.push(part);
                }
            }
            GithubApiResource::Blob(sha) => {
                segments.push("git").push("blobs").push(sha);
            }
        }
    }
    if matches!(resource, GithubApiResource::Contents) {
        url.query_pairs_mut()
            .append_pair("ref", raw.reference.as_str());
    }
    Ok(url)
}

async fn github_api_request(url: &reqwest::Url, accept: &str) -> anyhow::Result<reqwest::Response> {
    market_client()?
        .get(url.clone())
        .header(reqwest::header::ACCEPT, accept)
        .header(reqwest::header::USER_AGENT, GITHUB_API_USER_AGENT)
        .send()
        .await
        .with_context(|| format!("request GitHub API {url}"))?
        .error_for_status()
        .with_context(|| format!("GitHub API request failed: {url}"))
}

async fn fetch_github_contents(
    origin: &reqwest::Url,
    raw: &RawGithubPath,
    max_bytes: usize,
    label: &str,
) -> anyhow::Result<Vec<u8>> {
    let contents_url = github_api_url(origin, raw, GithubApiResource::Contents)?;
    let response = github_api_request(&contents_url, "application/vnd.github.object+json").await?;
    let metadata = read_bounded_response(
        response,
        github_contents_response_limit(max_bytes),
        "GitHub API metadata",
    )
    .await?;
    let contents: GithubContents =
        serde_json::from_slice(&metadata).context("parse GitHub API contents response")?;
    ensure!(
        contents.kind == "file",
        "GitHub API path is not a file: {}",
        raw.path
    );
    ensure!(
        contents.size <= max_bytes as u64,
        "{label} exceeds maximum allowed size ({max_bytes} bytes)"
    );
    ensure!(
        contents.sha.len() == 40 && contents.sha.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "GitHub API returned an invalid blob SHA"
    );
    if contents.encoding == "base64" && !contents.content.is_empty() {
        let compact: String = contents
            .content
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(compact.as_bytes())
            .context("decode GitHub API file content")?;
        ensure!(
            decoded.len() as u64 == contents.size && decoded.len() as u64 <= max_bytes as u64,
            "GitHub API file size mismatch"
        );
        return Ok(decoded);
    }
    if contents.encoding == "none" || contents.content.is_empty() {
        let blob_url = github_api_url(origin, raw, GithubApiResource::Blob(&contents.sha))?;
        let response = github_api_request(&blob_url, "application/vnd.github.raw+json").await?;
        let blob = read_bounded_response(response, max_bytes, label).await?;
        ensure!(
            blob.len() as u64 == contents.size,
            "GitHub API blob size mismatch"
        );
        return Ok(blob);
    }
    Err(anyhow!(
        "GitHub API returned unsupported content encoding: {}",
        contents.encoding
    ))
}

fn should_fallback(error: &anyhow::Error) -> bool {
    let Some(error) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<reqwest::Error>())
    else {
        return false;
    };
    if let Some(status) = error.status() {
        return status == reqwest::StatusCode::REQUEST_TIMEOUT || status.is_server_error();
    }
    error.is_connect() || error.is_timeout() || error.is_request() || error.is_body()
}

/// GitHub sends `Retry-After` in seconds. Only numeric values within the
/// client's maximum are honored; longer or other formats keep the original 429.
fn retry_after_seconds(response: &reqwest::Response) -> Option<Duration> {
    let value = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    let seconds = value.trim().parse::<u64>().ok()?;
    (seconds <= MAX_GITHUB_RETRY_AFTER_SECONDS).then(|| Duration::from_secs(seconds))
}

async fn fetch_bytes_direct(
    url: &str,
    max_bytes: usize,
    target: FetchTarget<'_>,
) -> anyhow::Result<Vec<u8>> {
    let client = market_client()?;
    let mut retried_rate_limit = false;
    loop {
        let response = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("{} from {url}", target.request))?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
            && !retried_rate_limit
            && let Some(delay) = retry_after_seconds(&response)
        {
            retried_rate_limit = true;
            tokio::time::sleep(delay).await;
            continue;
        }
        let response = response
            .error_for_status()
            .with_context(|| format!("{}: {url}", target.status))?;
        return read_bounded_response(response, max_bytes, target.label).await;
    }
}

async fn fetch_bytes_with_fallback(
    url: &str,
    max_bytes: usize,
    target: FetchTarget<'_>,
) -> anyhow::Result<Vec<u8>> {
    let primary = match fetch_bytes_direct(url, max_bytes, target).await {
        Ok(bytes) => return Ok(bytes),
        Err(error) => error,
    };
    let Some(raw) = parse_raw_github_url(url) else {
        return Err(primary);
    };
    if !should_fallback(&primary) {
        return Err(primary);
    }
    let origin = match github_api_origin() {
        Ok(origin) => origin,
        Err(error) => {
            return Err(primary.context(format!("GitHub API fallback unavailable: {error:#}")));
        }
    };
    warn!(
        target: "codex_mixin::plugin_market",
        url = %url,
        error = ?primary,
        "raw.githubusercontent.com request failed; retrying through the GitHub API"
    );
    match fetch_github_contents(&origin, &raw, max_bytes, target.label).await {
        Ok(bytes) => {
            debug!(
                target: "codex_mixin::plugin_market",
                url = %url,
                "plugin market fallback succeeded"
            );
            Ok(bytes)
        }
        Err(error) => Err(primary.context(format!("GitHub API fallback failed: {error:#}"))),
    }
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
    let bytes = fetch_bytes_with_fallback(&validated, MAX_MARKET_BYTES, MARKET_INDEX).await?;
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
    let owned = fetch_bytes_with_fallback(&validated, MAX_ARCHIVE_BYTES, PLUGIN_ARCHIVE).await?;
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
    if src_dir.is_file() {
        ensure!(
            src_dir
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip")),
            "unsupported local plugin file: {}. Choose a .zip file or extract the archive and select the folder containing mixin-plugin.json",
            src_dir.display()
        );
        let mut bytes = Vec::new();
        fs::File::open(src_dir)?
            .take(MAX_ARCHIVE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_ARCHIVE_BYTES,
            "plugin ZIP exceeds maximum archive size"
        );
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
            .with_context(|| format!("invalid plugin ZIP: {}", src_dir.display()))?;
        ensure!(
            archive.len() <= MAX_EXTRACTED_FILES * 2,
            "too many plugin ZIP entries"
        );
        archive
            .validate_header_consistency()
            .context("invalid plugin ZIP headers")?;
        ensure_owner_only_dir(staging_dir)?;
        let mut paths = std::collections::BTreeSet::new();
        let mut directories = std::collections::BTreeSet::new();
        let mut remaining = MAX_EXTRACTED_BYTES;
        let mut files = 0;
        for index in 0..archive.len() {
            let entry = archive.by_index(index).context(
                "cannot open plugin ZIP entry; use an unencrypted ZIP with Store or Deflate compression",
            )?;
            ensure!(!entry.is_symlink(), "plugin ZIP must not contain symlinks");
            let name = entry.name().context("invalid plugin ZIP entry name")?;
            ensure!(
                name.len() <= MAX_ARCHIVE_PATH_BYTES && !name.contains('\\'),
                "invalid plugin ZIP path"
            );
            let name = name.strip_prefix("./").unwrap_or(&name);
            if name.is_empty() && entry.is_dir() {
                continue;
            }
            let name = name.strip_suffix('/').unwrap_or(name);
            ensure!(
                name.split('/')
                    .all(crate::platform::is_portable_archive_component),
                "plugin ZIP contains a nonportable path"
            );
            let rel = Path::new(name);
            validate_safe_rel_path(rel)?;
            // Finder adds these alongside the single wrapper directory.
            if rel.starts_with("__MACOSX") || rel.file_name().is_some_and(|n| n == ".DS_Store") {
                continue;
            }
            let dst = staging_dir.join(rel);
            ensure!(
                paths.insert(name.to_lowercase()),
                "duplicate plugin ZIP path"
            );
            // ZIP writers may omit directory entries. Bound implicit parents before creating them.
            for dir in rel.ancestors().skip(usize::from(!entry.is_dir())) {
                if dir.as_os_str().is_empty() || !directories.insert(dir.to_owned()) {
                    break;
                }
                ensure!(
                    directories.len() <= MAX_EXTRACTED_FILES * 2,
                    "plugin ZIP has too many directories"
                );
            }
            if entry.is_dir() {
                ensure_owner_only_dir(&dst)?;
                continue;
            }
            files += 1;
            ensure!(
                files <= MAX_EXTRACTED_FILES,
                "plugin ZIP has too many files"
            );
            let mut data = Vec::new();
            entry
                .take(remaining + 1)
                .read_to_end(&mut data)
                .context("cannot read plugin ZIP entry")?;
            remaining = remaining
                .checked_sub(data.len() as u64)
                .context("plugin ZIP exceeds maximum unpacked size")?;
            ensure_owner_only_dir(dst.parent().context("invalid plugin ZIP path")?)?;
            write_owner_only(&dst, &data)?;
        }
        if !staging_dir.join(MANIFEST_FILE_NAME).is_file() {
            let nested = find_single_nested_manifest_dir(staging_dir)?.context(
                "plugin ZIP must contain mixin-plugin.json at the root or inside a single folder",
            )?;
            promote_nested_dir(&nested, staging_dir)?;
        }
        return super::store::read_package_manifest(staging_dir);
    }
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
    super::store::read_package_manifest(staging_dir)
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
    super::store::read_package_manifest(staging_dir)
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use tokio::net::TcpListener;

    use super::*;

    async fn spawn(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server address");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test server");
        });
        format!("http://{addr}")
    }

    fn target() -> FetchTarget<'static> {
        FetchTarget {
            label: "test file",
            request: "fetch test file",
            status: "test file fetch failed",
        }
    }

    async fn status_error(status: StatusCode) -> reqwest::Error {
        let app = Router::new().route("/", get(move || async move { (status, "denied") }));
        let base = spawn(app).await;
        let client = reqwest::Client::new();
        let response = client
            .get(format!("{base}/"))
            .send()
            .await
            .expect("send status test");
        response
            .error_for_status()
            .expect_err("expected an HTTP error")
    }

    #[tokio::test]
    async fn denial_statuses_do_not_fallback() {
        for status in [StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS] {
            let error = anyhow::Error::from(status_error(status).await);
            assert!(!should_fallback(&error), "{status} must not fallback");
        }
    }

    #[tokio::test]
    async fn retry_after_retries_the_same_source_once() {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let app = Router::new().route(
            "/",
            get(move || {
                let counter = Arc::clone(&counter);
                async move {
                    let attempt = counter.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "0")],
                            "rate limited",
                        )
                            .into_response()
                    } else {
                        (StatusCode::OK, "ok").into_response()
                    }
                }
            }),
        );
        let base = spawn(app).await;
        let bytes = fetch_bytes_direct(&format!("{base}/"), 1024, target())
            .await
            .expect("rate limit retry");
        assert_eq!(bytes, b"ok");
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn rate_limit_without_retry_after_does_not_retry() {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let app = Router::new().route(
            "/",
            get(move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::TOO_MANY_REQUESTS, "rate limited")
                }
            }),
        );
        let base = spawn(app).await;
        let error = fetch_bytes_direct(&format!("{base}/"), 1024, target())
            .await
            .expect_err("429 must fail");
        assert!(!should_fallback(&error), "429 must not fallback");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rate_limit_over_retry_after_cap_does_not_retry() {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let app = Router::new().route(
            "/",
            get(move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "120")],
                        "rate limited",
                    )
                }
            }),
        );
        let base = spawn(app).await;
        let error = fetch_bytes_direct(&format!("{base}/"), 1024, target())
            .await
            .expect_err("429 must fail");
        assert!(!should_fallback(&error), "429 must not fallback");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn forbidden_does_not_retry_or_fallback() {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let app = Router::new().route(
            "/",
            get(move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::FORBIDDEN, "denied")
                }
            }),
        );
        let base = spawn(app).await;
        let error = fetch_bytes_direct(&format!("{base}/"), 1024, target())
            .await
            .expect_err("403 must fail");
        assert!(!should_fallback(&error), "403 must not fallback");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }
}
