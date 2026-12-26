//! Download immutable native plugin packages from explicit sources.
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, ensure};
use base64::Engine;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use super::market::{MAX_ARCHIVE_BYTES, extract_tar_gz_safely, read_bounded_response, sha256_hex};
use crate::plugin::PluginManifest;

const NPM_REGISTRY: &str = "https://registry.npmjs.org";
const GITHUB_ARCHIVE_ORIGIN: &str = "https://codeload.github.com";
const NPM_REGISTRY_ENV: &str = "CODEX_MIXIN_PLUGIN_NPM_REGISTRY";
const GITHUB_ARCHIVE_ENV: &str = "CODEX_MIXIN_PLUGIN_GITHUB_ARCHIVE_ORIGIN";
const MAX_METADATA_BYTES: usize = 1024 * 1024;
// GitHub's public codeload service accepts full 40-digit Git commit IDs.
const GIT_COMMIT_HEX_BYTES: usize = 40;

#[derive(Clone)]
pub(crate) enum ExternalSource {
    Npm {
        package: String,
        version: semver::Version,
        origin: Url,
    },
    Github {
        repository: String,
        commit: String,
        origin: Url,
    },
}

#[derive(Deserialize)]
struct NpmMetadata {
    name: String,
    version: String,
    dist: NpmDistribution,
}

#[derive(Deserialize)]
struct NpmDistribution {
    tarball: String,
    integrity: String,
}

impl ExternalSource {
    pub(crate) fn parse(source: &str) -> anyhow::Result<Option<Self>> {
        if let Some(spec) = source.strip_prefix("npm:") {
            let (package, pinned) = spec
                .rsplit_once('@')
                .context("expected npm:PACKAGE@VERSION")?;
            ensure!(valid_npm_package(package), "invalid npm package name");
            let version = semver::Version::parse(pinned)
                .context("npm source requires an exact SemVer version")?;
            let origin = source_origin(NPM_REGISTRY_ENV, NPM_REGISTRY)?;
            return Ok(Some(Self::Npm {
                package: package.into(),
                version,
                origin,
            }));
        }
        if let Some(spec) = source.strip_prefix("github:") {
            let (repository, pinned) = spec
                .rsplit_once('@')
                .context("expected github:OWNER/REPOSITORY@COMMIT")?;
            let (owner, repo) = repository
                .split_once('/')
                .context("expected GitHub repository owner/name")?;
            ensure!(
                valid_github_segment(owner) && valid_github_segment(repo),
                "invalid GitHub repository"
            );
            ensure!(
                pinned.len() == GIT_COMMIT_HEX_BYTES
                    && pinned.bytes().all(|b| b.is_ascii_hexdigit()),
                "GitHub source requires a full 40-digit commit ID"
            );
            let origin = source_origin(GITHUB_ARCHIVE_ENV, GITHUB_ARCHIVE_ORIGIN)?;
            return Ok(Some(Self::Github {
                repository: repository.to_ascii_lowercase(),
                commit: pinned.to_ascii_lowercase(),
                origin,
            }));
        }
        Ok(None)
    }

    pub(crate) fn spec(&self) -> String {
        match self {
            Self::Npm {
                package, version, ..
            } => format!("npm:{package}@{version}"),
            Self::Github {
                repository, commit, ..
            } => format!("github:{repository}@{commit}"),
        }
    }

    pub(crate) fn identity(&self) -> String {
        match self {
            Self::Npm {
                package, origin, ..
            } => format!("npm:{}#{package}", origin.origin().ascii_serialization()),
            Self::Github {
                repository, origin, ..
            } => format!(
                "github:{}#{repository}",
                origin.origin().ascii_serialization()
            ),
        }
    }

    pub(crate) fn diagnostics(&self) -> Value {
        match self {
            Self::Npm {
                package,
                version,
                origin,
            } => {
                json!({"kind":"npm","package":package,"version":version.to_string(),"origin":origin.as_str(),"pinned":true})
            }
            Self::Github {
                repository,
                commit,
                origin,
            } => {
                json!({"kind":"github","repository":repository,"commit":commit,"origin":origin.as_str(),"pinned":true})
            }
        }
    }

    pub(crate) async fn latest_npm(&self) -> anyhow::Result<Option<Self>> {
        let Self::Npm {
            package,
            version,
            origin,
        } = self
        else {
            return Ok(None);
        };
        let metadata = metadata(origin, package, "latest").await?;
        let offered =
            semver::Version::parse(&metadata.version).context("invalid npm latest version")?;
        if offered.cmp_precedence(version).is_le() {
            return Ok(None);
        }
        Ok(Some(Self::Npm {
            package: package.clone(),
            version: offered,
            origin: origin.clone(),
        }))
    }

    pub(crate) async fn stage(&self, stage: &Path) -> anyhow::Result<(PluginManifest, Value)> {
        let (download, integrity) = match self {
            Self::Npm {
                package,
                version,
                origin,
            } => {
                let metadata = metadata(origin, package, &version.to_string()).await?;
                ensure!(
                    metadata.version == version.to_string(),
                    "npm registry returned a different version"
                );
                (
                    Url::parse(&metadata.dist.tarball)?,
                    Some(metadata.dist.integrity),
                )
            }
            Self::Github {
                repository,
                commit,
                origin,
            } => {
                let mut url = origin.clone();
                url.path_segments_mut()
                    .map_err(|_| anyhow::anyhow!("invalid GitHub archive origin"))?
                    .pop_if_empty()
                    .extend(repository.split('/'))
                    .push("tar.gz")
                    .push(commit);
                (url, None)
            }
        };
        let (label, setting) = match self {
            Self::Npm { .. } => ("npm archive", NPM_REGISTRY_ENV),
            Self::Github { .. } => ("GitHub archive", GITHUB_ARCHIVE_ENV),
        };
        let bytes = fetch(&download, MAX_ARCHIVE_BYTES, label, setting).await?;
        if let Some(integrity) = &integrity {
            verify_npm_integrity(integrity, &bytes)?;
        }
        let sha256 = sha256_hex(&bytes);
        let target = stage.to_path_buf();
        let manifest =
            tokio::task::spawn_blocking(move || extract_tar_gz_safely(&bytes, &target, true))
                .await?
                .context("source does not contain a valid native Mixin plugin")?;
        ensure!(
            manifest.schema_version == 2,
            "npm and GitHub sources require native manifest schema_version 2"
        );
        if let Self::Npm { version, .. } = self {
            ensure!(
                manifest.version == version.to_string(),
                "native manifest version does not match npm pin"
            );
        }
        let mut artifact = self.diagnostics();
        artifact["url"] = json!(download.as_str());
        artifact["sha256"] = json!(sha256);
        if let Some(integrity) = integrity {
            artifact["integrity"] = json!(integrity);
        }
        Ok((manifest, artifact))
    }
}

fn valid_npm_package(package: &str) -> bool {
    let valid = |name: &str| {
        !name.is_empty()
            && !name.starts_with(['.', '_'])
            && name.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
    };
    package.len() <= 214
        && if let Some(scoped) = package.strip_prefix('@') {
            scoped
                .split_once('/')
                .is_some_and(|(scope, name)| valid(scope) && valid(name))
        } else {
            valid(package)
        }
}

fn valid_github_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 100
        && !matches!(segment, "." | "..")
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn source_origin(variable: &str, default: &str) -> anyhow::Result<Url> {
    let raw = match std::env::var(variable) {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => default.to_owned(),
        Err(error) => return Err(error).context("plugin source origin must be UTF-8"),
    };
    let url = Url::parse(&raw).context("invalid plugin source origin")?;
    validate_url(&url)?;
    ensure!(
        url.path() == "/" && url.query().is_none(),
        "plugin source setting must be an origin"
    );
    Ok(url)
}

fn validate_url(url: &Url) -> anyhow::Result<()> {
    let numeric_loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    ensure!(
        (url.scheme() == "https" || (url.scheme() == "http" && numeric_loopback))
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "plugin source requires HTTPS or numeric loopback HTTP without credentials"
    );
    Ok(())
}

async fn metadata(origin: &Url, package: &str, version: &str) -> anyhow::Result<NpmMetadata> {
    let mut endpoint = origin.clone();
    endpoint
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid npm registry origin"))?
        .pop_if_empty()
        .push(package)
        .push(version);
    let bytes = fetch(
        &endpoint,
        MAX_METADATA_BYTES,
        "npm version metadata",
        NPM_REGISTRY_ENV,
    )
    .await?;
    // Serde type errors can quote private registry values in the CLI error chain.
    let metadata: NpmMetadata = serde_json::from_slice(&bytes).map_err(|_| {
        anyhow::anyhow!(
            "invalid npm version metadata from {}. Verify {NPM_REGISTRY_ENV} if set",
            origin.origin().ascii_serialization()
        )
    })?;
    ensure!(
        metadata.name == package,
        "npm registry returned a different package"
    );
    let tarball = Url::parse(&metadata.dist.tarball).context("invalid npm tarball URL")?;
    validate_url(&tarball)?;
    ensure!(
        tarball.origin() == origin.origin() && tarball.query().is_none(),
        "npm tarball must use the configured registry origin without query parameters"
    );
    Ok(metadata)
}

fn verify_npm_integrity(integrity: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let encoded = integrity
        .strip_prefix("sha512-")
        .context("npm tarball requires SHA-512 integrity")?;
    let expected = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .context("invalid npm tarball integrity")?;
    let actual = ring::digest::digest(&ring::digest::SHA512, bytes);
    ensure!(
        expected == actual.as_ref(),
        "npm tarball SHA-512 integrity mismatch"
    );
    Ok(())
}

async fn fetch(url: &Url, max_bytes: usize, label: &str, setting: &str) -> anyhow::Result<Vec<u8>> {
    static CLIENT: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
        crate::platform::proxy::auto_proxy(Client::builder())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
    });
    let client = CLIENT
        .as_ref()
        .map_err(|_| anyhow::anyhow!("could not create package download client"))?;
    // A registry can choose the archive path. Only its validated origin belongs in errors.
    let origin = url.origin().ascii_serialization();
    let network_error = |error: reqwest::Error| {
        let reason = if error.is_timeout() {
            "timed out"
        } else {
            "failed"
        };
        anyhow::Error::new(error.without_url()).context(format!(
            "{label} download from {origin} {reason}. Check the network and proxy. Verify {setting} if set"
        ))
    };
    let response = client
        .get(url.clone())
        .send()
        .await
        .map_err(network_error)?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        let hint = match status {
            status if status.is_redirection() => "HTTP redirects are disabled",
            reqwest::StatusCode::NOT_FOUND => "Check that the requested package or revision exists",
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                "Check your access to this source"
            }
            reqwest::StatusCode::TOO_MANY_REQUESTS => "Wait before retrying",
            _ => "Check service availability",
        };
        anyhow::bail!(
            "{label} download from {origin} returned HTTP {status}. {hint}. Verify {setting} if set"
        );
    }
    read_bounded_response(response, max_bytes, label)
        .await
        .map_err(|error| match error.downcast::<reqwest::Error>() {
            Ok(cause) => network_error(cause),
            Err(error) => error,
        })
}
