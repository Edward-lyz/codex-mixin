use anyhow::Context;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn release_target() -> anyhow::Result<&'static str> {
    target_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn target_for(os: &str, arch: &str) -> anyhow::Result<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-musl"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("windows", "x86_64") => Ok("x86_64-pc-windows-msvc"),
        ("windows", "aarch64") => Ok("aarch64-pc-windows-msvc"),
        _ => anyhow::bail!("automatic update is not available for {os}/{arch}"),
    }
}

pub fn unpack_release(archive: &Path, destination: &Path) -> anyhow::Result<()> {
    let mut command = std::process::Command::new("tar");
    command
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(destination)
        .arg("--strip-components=1");
    super::prepare_background_command(&mut command);
    let output = command
        .output()
        .context("unpack CLI release with system tar")?;
    anyhow::ensure!(
        output.status.success(),
        "unpack CLI release: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Extracts a single named member from a `.zip` archive into `destination`
/// using the OS `tar` tool (bsdtar on Windows 10+ and macOS).
pub fn unpack_zip_member(archive: &Path, member: &str, destination: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        !member.is_empty() && !member.starts_with('-') && !member.contains(".."),
        "invalid archive member path: {member}"
    );
    let mut command = std::process::Command::new("tar");
    command
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(destination)
        .arg(member);
    super::prepare_background_command(&mut command);
    let output = command
        .output()
        .context("unpack zip member with system tar")?;
    anyhow::ensure!(
        output.status.success(),
        "unpack zip member `{member}`: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

pub fn replace_executable(target: &Path, downloaded: &Path) -> anyhow::Result<()> {
    let parent = target
        .parent()
        .context("current executable has no parent directory")?;
    let token = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_nanos();
    let staged = parent.join(format!(".codex-mixin-update-{token}.new"));
    let backup = parent.join(format!(".codex-mixin-update-{token}.old"));
    fs::copy(downloaded, &staged)?;
    #[cfg(unix)]
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
    let replace_result: anyhow::Result<()> = (|| -> anyhow::Result<()> {
        fs::rename(target, &backup).with_context(|| {
            format!("failed to move current executable to {}", backup.display())
        })?;
        if let Err(error) = fs::rename(&staged, target) {
            fs::rename(&backup, target).with_context(|| {
                format!(
                    "failed to restore {} after update failure: {error}",
                    target.display()
                )
            })?;
            return Err(error.into());
        }
        let _ = fs::remove_file(&backup);
        Ok(())
    })();
    if replace_result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    replace_result
}
