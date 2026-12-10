use super::*;

pub(super) fn default_capability_path() -> PathBuf {
    stored_config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("web-search-capabilities.json")
}

pub(super) fn unix_seconds() -> anyhow::Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

// The network phase never holds the lock. Merge only the explicit observations
// (or invalidate only the affected routes) under the same cross-process lock.
pub(super) fn read_snapshot(path: &Path) -> anyhow::Result<Option<types::CapabilitySnapshot>> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let value: Value =
        serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))?;
    if value.get("version").and_then(Value::as_u64) != Some(types::CAPABILITY_FILE_VERSION) {
        return Ok(None);
    }
    serde_json::from_value(value)
        .map(Some)
        .with_context(|| format!("parse {}", path.display()))
}

pub(super) fn cache_lock(path: &Path) -> anyhow::Result<fs::File> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("json.lock"))?;
    crate::platform::lock_exclusive(&lock)?;
    Ok(lock)
}

pub(super) fn write_snapshot(
    path: &Path,
    snapshot: &types::CapabilitySnapshot,
) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(snapshot)?;
    bytes.push(b'\n');
    crate::platform::write_owner_only(path, &bytes)
}
