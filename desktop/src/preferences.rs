//! Desktop-only preferences. Keep the original file formats for upgrades and rollback.
use crate::store::Store;
use gpui_kit::{Context, Task};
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

    fn encode(self, store: &Store) -> serde_json::Result<Vec<u8>> {
        match self {
            Self::Pin => serde_json::to_vec(&store.pinned_quota),
            Self::TrayOrder => serde_json::to_vec(&store.tray_order.ids),
            Self::SidebarOrder => serde_json::to_vec(&store.sidebar_order.ids),
            Self::Hidden => serde_json::to_vec(&store.tray_hidden),
        }
    }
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

fn write(key: Preference, bytes: serde_json::Result<Vec<u8>>) -> anyhow::Result<()> {
    use std::io::Write as _;
    let dir = directory().ok_or_else(|| anyhow::anyhow!("no config directory"))?;
    let bytes = bytes?;
    std::fs::create_dir_all(&dir)?;
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    file.write_all(&bytes)?;
    file.persist(dir.join(key.file()))?;
    Ok(())
}

#[derive(Default)]
pub(crate) struct Saves {
    // One entry at most per preference, including while another file is being written.
    pending: std::collections::VecDeque<Preference>,
    writer: Option<Task<()>>,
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
                let Ok(Some((key, bytes))) = this.update(cx, |store, _| {
                    let Some(key) = store.saves.pending.pop_front() else {
                        // Drop the finished worker, retaining no serialized snapshot.
                        if let Some(writer) = store.saves.writer.take() {
                            writer.detach();
                        }
                        return None;
                    };
                    Some((key, key.encode(store)))
                }) else {
                    break;
                };
                if let Err(error) = smol::unblock(move || write(key, bytes)).await {
                    eprintln!("cannot save {}: {error:#}", key.file());
                    this.update(cx, |store, cx| {
                        if !store.saves.pending.contains(&key) {
                            *key.failed(store) = true;
                            cx.notify();
                        }
                    })
                    .ok();
                }
            }
        }));
    }
}
