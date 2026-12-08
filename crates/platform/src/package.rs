//! Operating-system and architecture names used by vendor download channels.

/// Go-style target names (`darwin`/`linux`/`windows`, `amd64`/`arm64`), as
/// used by the DUCX package channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PackageTarget {
    pub os: &'static str,
    pub arch: &'static str,
}

impl PackageTarget {
    /// Checks the host loader rather than the CLI's compilation target. The
    /// statically linked Linux CLI also runs on glibc hosts.
    pub fn linux_host_uses_musl(self) -> bool {
        #[cfg(target_os = "linux")]
        {
            use std::path::Path;

            let (musl_loader, gnu_loader) = match self.arch {
                "amd64" => ("/lib/ld-musl-x86_64.so.1", "/lib64/ld-linux-x86-64.so.2"),
                "arm64" => ("/lib/ld-musl-aarch64.so.1", "/lib/ld-linux-aarch64.so.1"),
                _ => return false,
            };
            Path::new("/etc/alpine-release").is_file()
                || (Path::new(musl_loader).is_file() && !Path::new(gnu_loader).is_file())
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}

pub fn package_target() -> anyhow::Result<PackageTarget> {
    package_target_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn package_target_for(os: &str, arch: &str) -> anyhow::Result<PackageTarget> {
    let os = match os {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "windows",
        other => anyhow::bail!("no vendor packages are published for OS {other}"),
    };
    let arch = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => anyhow::bail!("no vendor packages are published for architecture {other}"),
    };
    Ok(PackageTarget { os, arch })
}
