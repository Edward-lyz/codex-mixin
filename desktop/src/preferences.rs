//! Desktop-only preferences. Keep the original file formats for upgrades and rollback.
use crate::store::Store;
use gpui_kit::{Context, Task};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Preference {
    Pin,
    TrayOrder,
    SidebarOrder,
    Hidden,
}

impl Preference {
    fn file(self) -> &'static str {
        match self {
            Self::Pin => "tray-quota.json",
            Self::TrayOrder => "tray-provider-order.json",
            Self::SidebarOrder => "sidebar-provider-order.json",
            Self::Hidden => "tray-hidden-providers.json",
        }
    }

    fn failed(self, store: &mut Store) -> &mut bool {
        match self {
            Self::Pin => &mut store.pin_save_failed,
            Self::TrayOrder => &mut store.order_save_failed,
            Self::SidebarOrder => &mut store.sidebar_save_failed,
            Self::Hidden => &mut store.hidden_save_failed,
        }
    }

    fn snapshot(self, store: &mut Store) -> Update {
        match self {
            Self::Pin => Update::Replace(serde_json::to_vec(&store.pinned_quota)),
            Self::TrayOrder => Update::Replace(serde_json::to_vec(&store.tray_order.ids)),
            Self::SidebarOrder => Update::Replace(serde_json::to_vec(&store.sidebar_order.ids)),
            Self::Hidden => Update::Visibility(std::mem::take(&mut store.saves.visibility)),
        }
    }
}

enum Update {
    Replace(serde_json::Result<Vec<u8>>),
    Visibility(BTreeMap<String, bool>),
}

fn directory() -> Option<std::path::PathBuf> {
    dirs::config_local_dir().map(|dir| dir.join("Codex Mixin"))
}

fn read<T: serde::de::DeserializeOwned + Default>(dir: &Path, key: Preference) -> T {
    let path = dir.join(key.file());
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => return value,
            Err(error) => eprintln!("invalid {}: {error}", key.file()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => eprintln!("cannot read {}: {error}", key.file()),
    }
    T::default()
}

fn merge_visibility(
    dir: &Path,
    changes: &BTreeMap<String, bool>,
) -> anyhow::Result<BTreeSet<String>> {
    // Lock a stable sibling: persisting the data file replaces its inode.
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("tray-hidden-providers.lock"))?;
    lock.lock()?;
    let path = dir.join(Preference::Hidden.file());
    let mut hidden: BTreeSet<String> = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(hidden) => hidden,
            Err(error) => {
                // Preserve the exact input before rebuilding. Never treat an I/O
                // failure as an empty set or overwrite an earlier recovery copy.
                use std::io::Write as _;
                let mut backup = tempfile::Builder::new()
                    .prefix("tray-hidden-providers.corrupt-")
                    .suffix(".json")
                    .tempfile_in(dir)?;
                backup.write_all(&bytes)?;
                backup.as_file().sync_all()?;
                let (_, path) = backup.keep()?;
                eprintln!(
                    "invalid {}: {error}; backed up to {}",
                    Preference::Hidden.file(),
                    path.display()
                );
                BTreeSet::new()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
        Err(e) => return Err(e.into()),
    };
    for (id, hide) in changes {
        if *hide {
            hidden.insert(id.clone());
        } else {
            hidden.remove(id);
        }
    }
    write(dir, Preference::Hidden, &serde_json::to_vec(&hidden)?)?;
    Ok(hidden)
}

fn write(dir: &Path, key: Preference, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.persist(dir.join(key.file()))?;
    Ok(())
}

fn persist(key: Preference, update: &Update) -> anyhow::Result<Option<BTreeSet<String>>> {
    let dir = directory().ok_or_else(|| anyhow::anyhow!("no config directory"))?;
    std::fs::create_dir_all(&dir)?;
    match update {
        Update::Visibility(changes) => merge_visibility(&dir, changes).map(Some),
        Update::Replace(bytes) => {
            write(
                &dir,
                key,
                bytes.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?,
            )?;
            Ok(None)
        }
    }
}

#[derive(Default)]
pub(crate) struct Saves {
    // One entry at most per preference, including while another file is being written.
    pending: std::collections::VecDeque<Preference>,
    writer: Option<Task<()>>,
    visibility: BTreeMap<String, bool>,
}

impl Store {
    pub(crate) fn load_preferences(&mut self, cx: &mut Context<Self>) {
        if let Some(dir) = directory() {
            self.pinned_quota = read(&dir, Preference::Pin);
            self.tray_order.ids = read(&dir, Preference::TrayOrder);
            self.sidebar_order.ids = read(&dir, Preference::SidebarOrder);
            self.tray_hidden = read(&dir, Preference::Hidden);
            self.reindex_orders();
        }
        cx.on_app_quit(|store, _| {
            let writer = store.saves.writer.take();
            async move {
                if let Some(writer) = writer {
                    writer.await;
                }
            }
        })
        .detach();
    }

    pub(crate) fn save_visibility(&mut self, id: &str, cx: &mut Context<Self>) {
        self.saves
            .visibility
            .insert(id.to_owned(), self.tray_hidden.contains(id));
        self.save_preference(Preference::Hidden, cx);
    }

    pub(crate) fn save_preference(&mut self, key: Preference, cx: &mut Context<Self>) {
        *key.failed(self) = false;
        cx.notify();
        if !self.saves.pending.contains(&key) {
            self.saves.pending.push_back(key);
        }
        if self.saves.writer.is_some() {
            return;
        }
        self.saves.writer = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(Some((key, update))) = this.update(cx, |store, _| {
                    let Some(key) = store.saves.pending.pop_front() else {
                        // Drop the finished worker, retaining no serialized snapshot.
                        if let Some(writer) = store.saves.writer.take() {
                            writer.detach();
                        }
                        return None;
                    };
                    Some((key, key.snapshot(store)))
                }) else {
                    break;
                };
                let (update, result) = smol::unblock(move || {
                    let result = persist(key, &update);
                    (update, result)
                })
                .await;
                this.update(cx, |store, cx| match result {
                    Ok(Some(hidden))
                        if store.saves.visibility.is_empty() && hidden != store.tray_hidden =>
                    {
                        store.tray_hidden = hidden;
                        cx.notify();
                    }
                    Ok(_) => (),
                    Err(error) => {
                        eprintln!("cannot save {}: {error:#}", key.file());
                        // Keep failed edits for retry without replacing newer clicks.
                        if let Update::Visibility(changes) = update {
                            for (id, hide) in changes {
                                store.saves.visibility.entry(id).or_insert(hide);
                            }
                        }
                        if !store.saves.pending.contains(&key) {
                            *key.failed(store) = true;
                            cx.notify();
                        }
                    }
                })
                .ok();
            }
        }));
    }
}
