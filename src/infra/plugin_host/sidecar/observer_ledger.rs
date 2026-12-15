//! Host dispatch no longer inspects package identity or script hashes. Serialize data-
//! owning observer calls across CLI/gateway processes (including active probe writes).
use super::*;
pub(super) async fn guard(
    root: &Path,
    p: &LoadedPlugin,
    method: &str,
) -> anyhow::Result<Option<std::fs::File>> {
    if !p.manifest.permissions.fs_data
        || (p.manifest.extensions.is_empty()
            && !p
                .manifest
                .capabilities
                .hooks
                .contains(&crate::plugin::HookStage::OnTurnFinished))
        || !matches!(
            method,
            "observer.on_turn_finished"
                | "extension.attempt"
                | "extension.turn"
                | "extension.tick"
                | "probe.plan"
                | "probe.analyze"
                | "action.run"
                | "ui.render"
        )
    {
        return Ok(None);
    }
    let lock = root
        .join("observer-locks")
        .join(format!("{}.json", p.manifest.id));
    let data = p.data_dir.clone();
    // This is a one-time migration of old persisted state, not a runtime dispatch selector.
    let old = p.manifest.schema_version == 1 && p.manifest.id == "model-fingerprint";
    tokio::task::spawn_blocking(move || {
        let guard = crate::platform::oauth::lock_oauth(&lock)?;
        if old {
            preserve_legacy_ledger(&data)?;
        }
        Ok(Some(guard))
    })
    .await?
}
fn preserve_legacy_ledger(dir: &Path) -> anyhow::Result<()> {
    use std::io::Write;
    let source = dir.join("fingerprint-db.json");
    let backup = dir.join("fingerprint-db.before-stable-api-1.0.json");
    if backup.is_file() || !source.exists() {
        return Ok(());
    }
    let bytes = std::fs::read(&source)?;
    let ledger: Value = serde_json::from_slice(&bytes)
        .context("invalid legacy fingerprint ledger; original retained")?;
    ensure!(
        ledger.is_object(),
        "invalid legacy fingerprint ledger; original retained"
    );
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(backup)
        .context("save pre-migration fingerprint ledger")?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retains_ledger_bytes_and_never_replaces_the_snapshot() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("fingerprint-db.json");
        let old = br#"{"baselines":{"old":1},"evidence":[2],"pending_salts":{},"future":3}"#;
        std::fs::write(&path, old).unwrap();
        preserve_legacy_ledger(t.path()).unwrap();
        std::fs::write(&path, b"{}").unwrap();
        preserve_legacy_ledger(t.path()).unwrap();
        assert_eq!(
            std::fs::read(t.path().join("fingerprint-db.before-stable-api-1.0.json")).unwrap(),
            old
        );
    }
    #[test]
    fn malformed_existing_ledger_is_not_overwritten() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("fingerprint-db.json");
        std::fs::write(&path, b"{").unwrap();
        assert!(preserve_legacy_ledger(t.path()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"{");
    }
}
