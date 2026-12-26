//! File-system semantics that differ between operating systems: permission
//! bits, executable file names, file locks, and atomic replacement.

use std::fs;
use std::io::Write;
use std::path::Path;

/// File-name suffix of native executables (`.exe` on Windows, empty elsewhere).
pub const EXECUTABLE_SUFFIX: &str = std::env::consts::EXE_SUFFIX;

/// Reject file names with nonportable trailing characters, separators or
/// device aliases before extracting an externally supplied archive.
pub fn is_portable_archive_component(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    !["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2"
                    | "3"
                    | "4"
                    | "5"
                    | "6"
                    | "7"
                    | "8"
                    | "9"
                    | "\u{b9}"
                    | "\u{b2}"
                    | "\u{b3}"
            )
        })
    })
}

/// Native executable file name for a program stem, e.g. `codex` -> `codex.exe`.
pub fn executable_file_name(stem: &str) -> String {
    format!("{stem}{EXECUTABLE_SUFFIX}")
}

/// Replace `link` with a symlink to `target`. A directory link on Windows, a
/// plain symlink elsewhere. The new link is renamed over the old one, and
/// renaming a symlink replaces the link itself, so the name is never dropped.
pub fn replace_symlink(link: &Path, target: &Path) -> std::io::Result<()> {
    let temporary = link.with_file_name(format!(
        ".{}.link-{}",
        link.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("link"),
        std::process::id()
    ));
    let _ = fs::remove_file(&temporary);
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, &temporary)?;
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(target, &temporary)?;
    if let Err(error) = fs::rename(&temporary, link) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

/// Privacy of a file as far as the OS permission model can express it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OwnerOnlyStatus {
    /// Only the owner can read or write the file.
    Private,
    /// Group or other users have access; carries the POSIX mode bits.
    TooOpen(u32),
    /// The OS has no POSIX mode bits; privacy is governed by inherited ACLs.
    NotApplicable,
}

pub fn owner_only_status(metadata: &fs::Metadata) -> OwnerOnlyStatus {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 == 0 {
            OwnerOnlyStatus::Private
        } else {
            OwnerOnlyStatus::TooOpen(mode)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        OwnerOnlyStatus::NotApplicable
    }
}

/// Clear group/other permission bits (mode 0600). No-op where the OS has no
/// POSIX mode bits. Never spawns a process, so it is safe on warm paths.
pub fn set_owner_only_mode(path: &Path) -> std::io::Result<()> {
    set_mode(path, 0o600)
}

/// Directory counterpart of [`set_owner_only_mode`] (mode 0700).
pub fn set_owner_only_dir_mode(path: &Path) -> std::io::Result<()> {
    set_mode(path, 0o700)
}

/// Open-file counterpart of [`set_owner_only_mode`].
pub fn set_owner_only_mode_on(file: &fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

/// Mark a file as runnable by everyone and writable by its owner (0755).
/// Windows decides executability by file extension, so this is a no-op there.
pub fn make_executable(path: &Path) -> std::io::Result<()> {
    set_mode(path, 0o755)
}

/// Owner-only executable (mode 0700) for private helper binaries.
pub fn make_private_executable(path: &Path) -> std::io::Result<()> {
    set_mode(path, 0o700)
}

/// Open-file counterpart of [`make_private_executable`].
pub fn make_private_executable_on(file: &fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Take an exclusive advisory lock on an open file, blocking until acquired.
pub fn lock_exclusive(file: &fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        file.lock()
    }
    #[cfg(not(unix))]
    {
        fs2::FileExt::lock_exclusive(file)
    }
}

#[cfg(windows)]
static FILE_REPLACE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Atomically move a finished temporary file over `path`. Uses replace
/// semantics on Windows and rename on Unix, so the destination is never
/// deleted before the replacement is ready.
pub fn persist_temp_path(temporary: tempfile::TempPath, path: &Path) -> anyhow::Result<()> {
    // MoveFileEx can reject simultaneous replacements even when every source
    // handle is closed. Writes are a cold path, so serialize only this call.
    #[cfg(windows)]
    let _guard = FILE_REPLACE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    temporary.persist(path)?;
    Ok(())
}

/// Finish a blocking publication. New files were synced before publication.
/// For a reused file the caller passes the handle it read and verified, as
/// the previous writer could have stopped before syncing the contents.
/// Unix needs a separate flush of the directory entry. Windows flushes the
/// published file through a writable handle.
/// On error the name stays in place. The caller must retry the sync before
/// relying on this file as a recovery point for a destructive write.
pub fn sync_published_file(path: &Path, reused: Option<&fs::File>) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        if let Some(file) = reused {
            file.sync_all()?;
        }
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::File::open(parent)?.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = reused;
        fs::File::options().write(true).open(path)?.sync_all()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, reused);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "cannot sync a published file on this platform",
        ))
    }
}

pub fn write_atomic_if_changed(path: &Path, contents: &[u8]) -> anyhow::Result<bool> {
    if path.exists() && fs::read(path)? == contents {
        return Ok(false);
    }
    let existing_permissions = path
        .exists()
        .then(|| fs::metadata(path))
        .transpose()?
        .map(|metadata| metadata.permissions());
    replace_file_atomic(path, contents, existing_permissions, false)?;
    Ok(true)
}

pub fn write_owner_only(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    if path.exists() && fs::read(path)? == contents {
        return super::restrict_owner_only_file(path);
    }
    replace_file_atomic(path, contents, None, true)
}

fn replace_file_atomic(
    path: &Path,
    contents: &[u8],
    permissions: Option<fs::Permissions>,
    owner_only: bool,
) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(contents)?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions)?;
    }
    if owner_only {
        super::restrict_owner_only_file(temporary.path())?;
    }
    temporary.as_file().sync_all()?;
    persist_temp_path(temporary.into_temp_path(), path)?;
    Ok(())
}

pub fn ensure_owner_only_dir(path: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(path)?;
    super::restrict_owner_only_dir(path)
}
