//! On-demand, SHA-256 verified Node.js runtime provisioning for `node_stdio`
//! native plugins.
//!
//! Desktop packages intentionally omit the ~107 MB Node.js binary. Resolution
//! checks `CODEX_MIXIN_NODE`, an optional adjacent `node-runtime`, the managed
//! on-demand cache under `<plugin_root>/runtime/node/<version>/`, and system
//! `node >= 18` on `PATH`. Only when a `node_stdio` plugin is actually
//! installed or invoked and no Node.js 18+ runtime exists locally does
//! `ensure_plugin_node` stream-download, verify, and extract the pinned LTS
//! single binary on demand.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, anyhow, ensure};
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use ring::digest::{Context as Sha256Context, SHA256};

use crate::platform::{
    PackageTarget, ensure_owner_only_dir, executable_file_name, make_private_executable,
    package_target, persist_temp_path,
};

const NODE_VERSION: &str = "v22.23.5";
const DEFAULT_NODE_DIST_BASE: &str = "https://nodejs.org/dist";
const NODE_DIST_BASE_ENV: &str = "CODEX_MIXIN_NODE_DIST_URL";
const NODE_OVERRIDE_ENV: &str = "CODEX_MIXIN_NODE";
const MAX_NODE_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;
const NODE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const NODE_VERSION_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
enum ArchiveKind {
    TarGz,
    Zip,
}

#[derive(Clone, Copy)]
struct PinnedNodeAsset {
    archive: &'static str,
    sha256: &'static str,
    root_dir: &'static str,
    in_bin_subdir: bool,
    kind: ArchiveKind,
}

impl PinnedNodeAsset {
    fn member_path(self) -> String {
        let exe = executable_file_name("node");
        if self.in_bin_subdir {
            format!("{}/bin/{exe}", self.root_dir)
        } else {
            format!("{}/{exe}", self.root_dir)
        }
    }
}

fn pinned_asset(target: PackageTarget) -> anyhow::Result<PinnedNodeAsset> {
    if target.linux_host_uses_musl() {
        ensure!(
            target.arch == "amd64",
            "install Node.js 18 or newer for Linux ARM64 musl; Node.js does not publish an official runtime for this target"
        );
        return Ok(PinnedNodeAsset {
            archive: "node-v22.23.5-linux-x64-musl.tar.gz",
            sha256: "83b8ba916eb22e89ba8274426a40f7aa0011c6e4c5ff77a5b03793f781a90786",
            root_dir: "node-v22.23.5-linux-x64-musl",
            in_bin_subdir: true,
            kind: ArchiveKind::TarGz,
        });
    }
    match (target.os, target.arch) {
        ("darwin", "arm64") => Ok(PinnedNodeAsset {
            archive: "node-v22.23.5-darwin-arm64.tar.gz",
            sha256: "e7131995759b61a0170b646010d2ad35a5d37b4cb0d471f3e8317eac6f742f3d",
            root_dir: "node-v22.23.5-darwin-arm64",
            in_bin_subdir: true,
            kind: ArchiveKind::TarGz,
        }),
        ("darwin", "amd64") => Ok(PinnedNodeAsset {
            archive: "node-v22.23.5-darwin-x64.tar.gz",
            sha256: "c53383238206b9ae4db23c5d8a63645e2e753bec8ab51a49cc81939aa64e9422",
            root_dir: "node-v22.23.5-darwin-x64",
            in_bin_subdir: true,
            kind: ArchiveKind::TarGz,
        }),
        ("linux", "arm64") => Ok(PinnedNodeAsset {
            archive: "node-v22.23.5-linux-arm64.tar.gz",
            sha256: "8bd3dc69eee8f3f226315a80d7d1d4faccf217a4c8fae500168ac2e38f3bdba3",
            root_dir: "node-v22.23.5-linux-arm64",
            in_bin_subdir: true,
            kind: ArchiveKind::TarGz,
        }),
        ("linux", "amd64") => Ok(PinnedNodeAsset {
            archive: "node-v22.23.5-linux-x64.tar.gz",
            sha256: "c54118104acc524633b5abe106bbf44a53126ec8b4e5fa105cb92b5d7de8a1a1",
            root_dir: "node-v22.23.5-linux-x64",
            in_bin_subdir: true,
            kind: ArchiveKind::TarGz,
        }),
        ("windows", "arm64") => Ok(PinnedNodeAsset {
            archive: "node-v22.23.5-win-arm64.zip",
            sha256: "c1856817f611738c77534efbff8a5a17990593eab24046bc8d2c23a77a160d13",
            root_dir: "node-v22.23.5-win-arm64",
            in_bin_subdir: false,
            kind: ArchiveKind::Zip,
        }),
        ("windows", "amd64") => Ok(PinnedNodeAsset {
            archive: "node-v22.23.5-win-x64.zip",
            sha256: "4a191082e9706866830379d577d2cc8a50c776fcd9436a8d061b063ed0d9a0e3",
            root_dir: "node-v22.23.5-win-x64",
            in_bin_subdir: false,
            kind: ArchiveKind::Zip,
        }),
        (os, arch) => anyhow::bail!("no managed Node.js runtime is pinned for {os}/{arch}"),
    }
}

fn managed_node_path(plugin_root: &Path) -> PathBuf {
    plugin_root
        .join("runtime")
        .join("node")
        .join(NODE_VERSION)
        .join(executable_file_name("node"))
}

/// Checks locally available Node.js 18+ runtimes without triggering a download.
pub(crate) async fn plugin_node() -> Option<(PathBuf, String)> {
    let managed = super::root().ok().map(|root| managed_node_path(&root));
    plugin_node_with_managed(managed).await
}

async fn plugin_node_in(plugin_root: &Path) -> Option<(PathBuf, String)> {
    plugin_node_with_managed(Some(managed_node_path(plugin_root))).await
}

async fn plugin_node_with_managed(managed: Option<PathBuf>) -> Option<(PathBuf, String)> {
    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var(NODE_OVERRIDE_ENV) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    if let Ok(executable) = std::env::current_exe()
        && let Some(dir) = executable.parent()
    {
        let bundled = dir.join("node-runtime").join(executable_file_name("node"));
        if bundled.is_file() {
            candidates.push(bundled);
        }
    }
    if let Some(path) = managed.filter(|path| path.is_file()) {
        candidates.push(path);
    }
    if let Some(system_node) = crate::platform::agent_cli::find_command("node") {
        candidates.push(system_node);
    }
    for node in candidates {
        if let Some(version) = verify_node_binary(&node).await {
            return Some((node, version));
        }
    }
    None
}

async fn verify_node_binary(node: &Path) -> Option<String> {
    let mut command = tokio::process::Command::new(node);
    crate::platform::prepare_background_tokio_command(&mut command);
    crate::platform::apply_safe_plugin_env(&mut command);
    let result = tokio::time::timeout(
        NODE_VERSION_TIMEOUT,
        command.kill_on_drop(true).arg("--version").output(),
    )
    .await;
    let Ok(Ok(output)) = result else {
        return None;
    };
    if !output.status.success() {
        return None;
    }
    let version = std::str::from_utf8(&output.stdout).ok()?.trim();
    let version_number = version.strip_prefix('v')?;
    let parsed = semver::Version::parse(version_number).ok()?;
    (parsed.major >= 18).then(|| version.to_owned())
}

/// Returns a verified Node.js 18+ binary, downloading and SHA-256 verifying
/// the pinned LTS binary into `<plugin_root>/runtime/node/<version>/` on demand
/// when no local runtime is available.
pub(crate) async fn ensure_plugin_node(plugin_root: &Path) -> anyhow::Result<(PathBuf, String)> {
    if let Some(found) = plugin_node_in(plugin_root).await {
        return Ok(found);
    }
    let runtime_root = plugin_root.join("runtime").join("node");
    let lock_root = runtime_root.clone();
    let download_lock = tokio::task::spawn_blocking(move || -> anyhow::Result<File> {
        ensure_owner_only_dir(&lock_root)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_root.join("download.lock"))
            .context("open Node.js runtime download lock")
    })
    .await??;
    // A desktop query and the gateway may provision the same runtime from
    // different processes. The lock is released when this file is dropped.
    tokio::time::timeout(NODE_DOWNLOAD_TIMEOUT, async {
        loop {
            match fs2::FileExt::try_lock_exclusive(&download_lock) {
                Ok(()) => return Ok(()),
                Err(error)
                    if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
                {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .context("timed out waiting for Node.js runtime download lock")?
    .context("lock Node.js runtime download")?;
    if let Some(found) = plugin_node_in(plugin_root).await {
        return Ok(found);
    }

    let target = package_target()?;
    let asset = pinned_asset(target)?;
    let dist_base = std::env::var(NODE_DIST_BASE_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_NODE_DIST_BASE.to_owned());
    let url = format!(
        "{}/{}/{}",
        dist_base.trim_end_matches('/'),
        NODE_VERSION,
        asset.archive
    );

    let archive_temp =
        tempfile::NamedTempFile::new_in(&runtime_root).context("create Node.js download file")?;
    let archive_path = archive_temp.path().to_path_buf();

    tracing::info!(
        version = NODE_VERSION,
        archive = asset.archive,
        "downloading verified Node.js runtime on demand for native plugins"
    );
    download_and_verify_archive(&url, asset.sha256, &archive_path).await?;

    let target_path = managed_node_path(plugin_root);
    let target_for_extract = target_path.clone();
    tokio::task::spawn_blocking(move || {
        // Keep the file lock and temporary archive alive until extraction
        // finishes, even if the caller cancels this async operation.
        let _download_lock = download_lock;
        extract_node_binary(archive_temp.path(), asset, &target_for_extract)
    })
    .await??;

    let version = verify_node_binary(&target_path).await.ok_or_else(|| {
        anyhow!(
            "downloaded Node.js runtime at {} failed version verification",
            target_path.display()
        )
    })?;
    Ok((target_path, version))
}

async fn download_and_verify_archive(
    url: &str,
    expected_sha256: &str,
    destination: &Path,
) -> anyhow::Result<()> {
    let client = crate::platform::proxy::auto_proxy(reqwest::Client::builder())
        .timeout(NODE_DOWNLOAD_TIMEOUT)
        .build()
        .context("build HTTP client for Node.js runtime download")?;
    let response = client
        .get(url)
        .header(
            reqwest::header::USER_AGENT,
            concat!("codex-mixin/", env!("CARGO_PKG_VERSION")),
        )
        .send()
        .await
        .with_context(|| format!("download Node.js runtime from {url}"))?
        .error_for_status()
        .with_context(|| format!("Node.js runtime download failed for {url}"))?;

    let mut file = tokio::fs::File::create(destination)
        .await
        .context("open temporary Node.js archive")?;
    let mut stream = response.bytes_stream();
    let mut hasher = Sha256Context::new(&SHA256);
    let mut total = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("read Node.js runtime stream")?;
        total = total.saturating_add(chunk.len());
        ensure!(
            total <= MAX_NODE_ARCHIVE_BYTES,
            "Node.js runtime archive exceeds {} bytes",
            MAX_NODE_ARCHIVE_BYTES
        );
        hasher.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .context("write temporary Node.js archive")?;
    }
    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .context("flush temporary Node.js archive")?;
    drop(file);

    let digest = hasher.finish();
    let actual_sha256: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    ensure!(
        actual_sha256 == expected_sha256,
        "Node.js runtime SHA-256 mismatch: expected {expected_sha256}, got {actual_sha256}"
    );
    Ok(())
}

fn extract_node_binary(
    archive_path: &Path,
    asset: PinnedNodeAsset,
    destination: &Path,
) -> anyhow::Result<()> {
    let parent = destination
        .parent()
        .context("managed Node.js path has no parent")?;
    ensure_owner_only_dir(parent)?;

    let member = asset.member_path();
    let license_member = format!("{}/LICENSE", asset.root_dir);
    let mut staged =
        tempfile::NamedTempFile::new_in(parent).context("create staged Node.js executable")?;
    let mut license =
        tempfile::NamedTempFile::new_in(parent).context("create staged Node.js license")?;
    match asset.kind {
        ArchiveKind::TarGz => {
            let file = File::open(archive_path).context("open Node.js tar.gz archive")?;
            let decoder = GzDecoder::new(io::BufReader::new(file));
            let mut archive = tar::Archive::new(decoder);
            let mut found_binary = false;
            let mut found_license = false;
            for entry in archive.entries().context("read Node.js tar entries")? {
                let mut entry = entry.context("read Node.js tar entry")?;
                let path = entry.path().context("read Node.js tar entry path")?;
                if path == Path::new(&member) {
                    ensure!(
                        entry.header().entry_type().is_file(),
                        "Node.js binary must be a regular file"
                    );
                    io::copy(&mut entry, &mut staged)
                        .context("extract Node.js binary from tar.gz")?;
                    found_binary = true;
                } else if path == Path::new(&license_member) {
                    ensure!(
                        entry.header().entry_type().is_file(),
                        "Node.js license must be a regular file"
                    );
                    io::copy(&mut entry, &mut license)
                        .context("extract Node.js license from tar.gz")?;
                    found_license = true;
                }
                if found_binary && found_license {
                    break;
                }
            }
            ensure!(
                found_binary && found_license,
                "Node.js archive must contain `{member}` and `{license_member}`"
            );
        }
        ArchiveKind::Zip => {
            let scratch = tempfile::tempdir_in(parent).context("create Node.js zip scratch dir")?;
            crate::platform::update::unpack_zip_member(archive_path, &member, scratch.path())?;
            let extracted = scratch.path().join(&member);
            ensure!(
                extracted.is_file(),
                "extracted Node.js binary missing at {}",
                extracted.display()
            );
            let mut reader = File::open(&extracted).context("open extracted Node.js binary")?;
            io::copy(&mut reader, &mut staged).context("stage extracted Node.js binary")?;
            crate::platform::update::unpack_zip_member(
                archive_path,
                &license_member,
                scratch.path(),
            )?;
            let mut reader = File::open(scratch.path().join(&license_member))
                .context("open extracted Node.js license")?;
            io::copy(&mut reader, &mut license).context("stage extracted Node.js license")?;
        }
    }
    staged.flush().context("flush staged Node.js binary")?;
    license.flush().context("flush staged Node.js license")?;
    persist_temp_path(license.into_temp_path(), &parent.join("LICENSE"))?;
    let staged_path = staged.into_temp_path();
    make_private_executable(&staged_path)?;
    persist_temp_path(staged_path, destination)?;
    Ok(())
}
