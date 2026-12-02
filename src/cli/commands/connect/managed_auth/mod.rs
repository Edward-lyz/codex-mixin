//! Managed DUCX authentication carrier installation and session checks.

pub(in crate::cli) mod session;
pub(in crate::cli) mod setup;

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    fn versioned_install(root: &std::path::Path, version: &str) {
        let directory = root.join(format!("baidu-cx-darwin-arm64-{version}"));
        fs::create_dir_all(directory.join("bin")).unwrap();
        fs::write(directory.join("bin/ducx"), version).unwrap();
    }

    #[test]
    fn dangling_versioned_link_follows_the_installed_version() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        versioned_install(root, "10.172.0.1");
        std::os::unix::fs::symlink(
            "/nowhere/baidu-cx-darwin-arm64-10.167.0.2",
            root.join("baidu-cx"),
        )
        .unwrap();

        assert!(super::setup::repoint_versioned_symlink(root).unwrap());

        assert_eq!(
            fs::read_link(root.join("baidu-cx")).unwrap(),
            std::path::PathBuf::from("baidu-cx-darwin-arm64-10.172.0.1")
        );
        assert!(root.join("baidu-cx/bin/ducx").is_file());
    }

    #[test]
    fn newest_version_wins_when_several_remain() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        versioned_install(root, "10.166.0.2");
        versioned_install(root, "10.172.0.1");
        std::os::unix::fs::symlink("baidu-cx-darwin-arm64-10.153.4.3", root.join("baidu-cx"))
            .unwrap();

        assert!(super::setup::repoint_versioned_symlink(root).unwrap());
        assert_eq!(
            fs::read_link(root.join("baidu-cx")).unwrap(),
            std::path::PathBuf::from("baidu-cx-darwin-arm64-10.172.0.1")
        );
    }

    #[test]
    fn current_installs_and_live_links_stay_untouched() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        fs::create_dir_all(root.join("baidu-cx/bin")).unwrap();
        fs::write(root.join("baidu-cx/bin/ducx"), "current").unwrap();
        assert!(!super::setup::repoint_versioned_symlink(root).unwrap());

        let linked = tempfile::tempdir().unwrap();
        let linked = linked.path();
        versioned_install(linked, "10.172.0.1");
        std::os::unix::fs::symlink("baidu-cx-darwin-arm64-10.172.0.1", linked.join("baidu-cx"))
            .unwrap();
        assert!(super::setup::repoint_versioned_symlink(linked).unwrap());
        assert_eq!(
            fs::read_link(linked.join("baidu-cx")).unwrap(),
            std::path::PathBuf::from("baidu-cx-darwin-arm64-10.172.0.1")
        );
    }

    /// The link may point outside the managed directory: Baidu CX keeps the
    /// versioned runtime under the user install (`~/.baidu-cx`), while the
    /// managed link lives under `~/.codex-mixin`. The replacement has to be
    /// found next to the old target, not next to the link.
    #[test]
    fn dangling_link_finds_the_version_beside_its_target() {
        let managed = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        versioned_install(install.path(), "10.172.0.1");
        std::os::unix::fs::symlink(
            install
                .path()
                .join("baidu-cx-darwin-arm64-10.167.0.2")
                .as_os_str(),
            managed.path().join("baidu-cx"),
        )
        .unwrap();

        assert!(super::setup::repoint_versioned_symlink(managed.path()).unwrap());

        let retargeted = fs::read_link(managed.path().join("baidu-cx")).unwrap();
        assert_eq!(
            retargeted,
            install.path().join("baidu-cx-darwin-arm64-10.172.0.1")
        );
        assert!(managed.path().join("baidu-cx/bin/ducx").is_file());
        assert_eq!(
            fs::read(managed.path().join("baidu-cx/bin/ducx")).unwrap(),
            b"10.172.0.1"
        );
    }
}
