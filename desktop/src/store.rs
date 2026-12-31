//! Shared, lightweight application state: the latest gateway status,
//! provider snapshot and interface contract, plus the single queue of
//! configuration changes. Pages keep their own drafts and page data.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global, SharedString, Task};

use crate::cli::{Cli, CliError, CliResult, Progress, Secret};
use crate::model::{Autostart, Interface, ProviderList, QuotaEntry, ServiceStatus};
use crate::provider_order::Order;
use crate::startup;
use crate::updater::{APP_VERSION, is_newer};

const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(20);
pub(crate) const QUOTA_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const GATEWAY_UPDATE_RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// The latest successful value plus the failure of the most recent attempt.
/// A failed refresh keeps the previous value visible.
pub struct Snapshot<T> {
    pub value: Option<T>,
    pub error: Option<SharedString>,
    pub loading: bool,
    /// A refresh was requested while one was in flight; the in-flight result
    /// may predate a change, so the query runs again when it lands.
    stale: bool,
}

impl<T> Default for Snapshot<T> {
    fn default() -> Self {
        Self {
            value: None,
            error: None,
            loading: false,
            stale: false,
        }
    }
}

impl<T> Snapshot<T> {
    /// Marks a query as started; `false` means one is already running and
    /// will be repeated when it finishes.
    pub(crate) fn begin(&mut self) -> bool {
        if self.loading {
            self.stale = true;
            return false;
        }
        self.loading = true;
        true
    }

    /// Stores the result and reports whether the query must run again.
    pub(crate) fn finish(&mut self, result: CliResult<T>) -> bool {
        self.loading = false;
        match result {
            Ok(value) => {
                self.value = Some(value);
                self.error = None;
            }
            Err(error) => self.error = Some(error.message.into()),
        }
        std::mem::take(&mut self.stale)
    }
}

/// A configuration change the shell asks the CLI to perform.
pub struct Change {
    pub label: SharedString,
    pub args: Vec<String>,
    pub secrets: Vec<Secret>,
    /// Run `config apply` after a successful change.
    pub apply: bool,
    pub repair_startup_on_denied: bool,
}

impl Change {
    pub fn new(
        label: impl Into<SharedString>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            label: label.into(),
            args: args.into_iter().map(Into::into).collect(),
            secrets: Vec::new(),
            apply: false,
            repair_startup_on_denied: false,
        }
    }

    pub fn applied(mut self) -> Self {
        self.apply = true;
        self
    }
}

pub enum StoreEvent {
    /// A change finished; views show the outcome in their own window.
    ChangeFinished {
        label: SharedString,
        result: Result<String, CliError>,
    },
}

/// Local counters only. Never send a poll to every paired host to discover
/// whether a device was active.
#[derive(serde::Deserialize)]
struct UsageCount {
    provider_id: String,
    request_count: u64,
}

pub(crate) struct RelayUsageChanged(pub Vec<String>);

pub struct Store {
    cli: Arc<Cli>,
    pub service: Snapshot<ServiceStatus>,
    pub providers: Snapshot<ProviderList>,
    pub interface: Snapshot<Interface>,
    pub quotas: BTreeMap<String, Snapshot<Vec<QuotaEntry>>>,
    /// Desktop preference only: CLI provider and quota IDs, never a cached balance.
    pub(crate) pinned_quota: Option<(String, String)>,
    pub(crate) pin_save_failed: bool,
    /// An empty order follows the CLI list. Never change routing for a UI sort.
    pub(crate) saves: crate::preferences::Saves,
    pub(crate) tray_order: Order,
    pub(crate) order_save_failed: bool,
    pub(crate) sidebar_order: Order,
    pub(crate) sidebar_save_failed: bool,
    pub(crate) tray_hidden: std::collections::BTreeSet<String>,
    pub(crate) hidden_save_failed: bool,
    last_pin_refresh: Option<Instant>,
    relay_counts: BTreeMap<String, u64>,
    last_relay_check: Option<Instant>,
    checking_relays: bool,
    /// Running changes in start order, each with its label and latest
    /// progress line.
    running: Vec<(u64, SharedString, Option<SharedString>)>,
    next_change: u64,
    /// Bumped after every change so pages reload their own data.
    pub revision: u64,
    background: bool,
    preview: bool,
    /// A gateway already configured at launch may have opted out of login startup.
    gateway_configured_at_launch: Option<bool>,
    gateway_launch_pending: bool,
    gateway_update_after: Option<Instant>,
    _poll: Task<()>,
}

impl EventEmitter<StoreEvent> for Store {}
impl EventEmitter<RelayUsageChanged> for Store {}

struct GlobalStore(Entity<Store>);

impl Global for GlobalStore {}

impl Store {
    pub fn init(
        cli: Arc<Cli>,
        background: bool,
        update_relaunch: bool,
        preview: bool,
        cx: &mut App,
    ) {
        let store = cx.new(|cx| {
            let poll = cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(STATUS_POLL_INTERVAL).await;
                    if this
                        .update(cx, |store: &mut Store, cx| {
                            store.refresh_status(cx);
                            // Reuse the status tick; panel and Usage reads also
                            // reset this deadline, so they don't double the poll rate.
                            if let Some((id, _)) = store.visible_pin()
                                && store
                                    .last_pin_refresh
                                    .is_none_or(|last| last.elapsed() >= QUOTA_REFRESH_INTERVAL)
                            {
                                if let Some(list) = &store.providers.value {
                                    // A timer-driven CLI query would open a fresh relay
                                    // connection every minute, even behind a hidden tray.
                                    if let Some(provider) =
                                        list.providers.iter().find(|p| p.enabled && p.id == *id)
                                    {
                                        if provider.remote_relay {
                                            store.check_relay_activity(cx);
                                        } else {
                                            store.refresh_quota(&id.clone(), cx);
                                        }
                                    }
                                } else if !store.providers.loading {
                                    store.refresh_providers(cx);
                                }
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let mut store = Self {
                cli,
                service: Snapshot::default(),
                providers: Snapshot::default(),
                interface: Snapshot::default(),
                quotas: BTreeMap::new(),
                pinned_quota: None,
                pin_save_failed: false,
                saves: Default::default(),
                tray_order: Order::default(),
                order_save_failed: false,
                sidebar_order: Order::default(),
                sidebar_save_failed: false,
                tray_hidden: Default::default(),
                hidden_save_failed: false,
                last_pin_refresh: None,
                relay_counts: BTreeMap::new(),
                last_relay_check: None,
                checking_relays: false,
                running: Vec::new(),
                next_change: 0,
                revision: 0,
                background,
                preview,
                gateway_configured_at_launch: None,
                gateway_launch_pending: !update_relaunch,
                gateway_update_after: update_relaunch.then(Instant::now),
                _poll: poll,
            };
            if preview {
                store.refresh_status(cx);
                // Read-only usage can also select a paired gateway. Leave
                // managed clients, quota polling and settings untouched.
                store.refresh_providers(cx);
            } else {
                store.refresh_all(cx);
            }
            store
        });
        cx.set_global(GlobalStore(store));
    }

    pub fn global(cx: &App) -> Entity<Store> {
        cx.global::<GlobalStore>().0.clone()
    }

    pub fn reopen(cx: &mut App) {
        if let Some(store) = cx.try_global::<GlobalStore>().map(|store| store.0.clone()) {
            store.update(cx, |store, cx| {
                if store.background {
                    store.background = false;
                    store.gateway_launch_pending = store.gateway_update_after.is_none();
                    store.refresh_status(cx);
                }
            });
        }
    }

    pub fn cli(&self) -> Arc<Cli> {
        self.cli.clone()
    }

    pub fn preview(&self) -> bool {
        self.preview
    }

    pub(crate) fn visible_pin(&self) -> Option<&(String, String)> {
        self.pinned_quota
            .as_ref()
            .filter(|(id, _)| !self.tray_hidden.contains(id))
    }

    pub fn refresh_all(&mut self, cx: &mut Context<Self>) {
        self.refresh_status(cx);
        self.refresh_providers(cx);
        if self.interface.value.is_none() {
            self.refresh_interface(cx);
        }
    }

    /// Label and latest progress line of the oldest running change.
    pub fn busy(&self) -> Option<(SharedString, Option<SharedString>)> {
        self.running
            .first()
            .map(|(_, label, detail)| (label.clone(), detail.clone()))
    }

    pub fn refresh_status(&mut self, cx: &mut Context<Self>) {
        if !self.service.begin() {
            return;
        }
        let cli = self.cli.clone();
        cx.spawn(async move |this, cx| {
            let result =
                cli_thread(move || cli.query::<ServiceStatus>(&["service", "status", "--json"]))
                    .await;
            this.update(cx, |store, cx| {
                // Activity changes on every idle poll. Keep it for update
                // reconciliation without invalidating every open window.
                // Include new display fields here; errors only render their message.
                let reload_catalog = result.as_ref().is_ok_and(|next| {
                    next.config_revision.is_some()
                        && store
                            .service
                            .value
                            .as_ref()
                            .is_some_and(|last| last.config_revision != next.config_revision)
                });
                let changed = match &result {
                    Ok(status) => {
                        store
                            .gateway_configured_at_launch
                            .get_or_insert(status.configured);
                        let previous = store.service.value.as_ref();
                        store.service.error.is_some()
                            || previous.is_none_or(|old| {
                                old.configured != status.configured
                                    || old.gateway != status.gateway
                                    || old.endpoint != status.endpoint
                                    || old.gateway_update_pending != status.gateway_update_pending
                                    || old.gateway_bind_pending != status.gateway_bind_pending
                                    || old.gateway_version != status.gateway_version
                                    || old.provider_readiness != status.provider_readiness
                                    || old.error != status.error
                                    || old.official_ech != status.official_ech
                                    || old.degraded_providers() != status.degraded_providers()
                            })
                    }
                    Err(error) => store.service.error.as_deref() != Some(error.message.as_str()),
                };
                if store.service.finish(result) {
                    store.refresh_status(cx);
                } else if store.service.error.is_none() && store.running.is_empty() {
                    store.reconcile_gateway_at_launch(cx);
                }
                if reload_catalog {
                    // The daemon can publish a new remote catalog without a
                    // desktop command or any change in provider health.
                    store.refresh_providers(cx);
                }
                if changed {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn reconcile_gateway_at_launch(&mut self, cx: &mut Context<Self>) {
        if self.preview {
            return;
        }
        let Some(status) = &self.service.value else {
            return;
        };
        if status.gateway_bind_pending.is_some() {
            // Keep the transaction eligible if the owner restores the old address.
            self.gateway_update_after.get_or_insert_with(Instant::now);
            self.gateway_launch_pending = false;
            return;
        }
        if status.gateway_update_pending {
            self.gateway_update_after.get_or_insert_with(Instant::now);
        }
        // A fresh desktop launch can still find the previous gateway after
        // an update, even if the background desktop process already quit.
        if self.gateway_launch_pending && status.configured && !status.is_stopped() {
            match status.gateway_version.as_deref() {
                Some(version) if is_newer(APP_VERSION, version) => {
                    self.gateway_update_after.get_or_insert_with(Instant::now);
                }
                Some(APP_VERSION) if status.is_running() => {}
                Some(APP_VERSION) => return,
                _ => {
                    // A newer or unidentifiable listener is not our upgrade target.
                    self.gateway_launch_pending = false;
                    return;
                }
            }
        }
        let Some(retry_after) = self.gateway_update_after else {
            if status.configured && std::mem::take(&mut self.gateway_launch_pending) {
                self.start_gateway_at_launch(cx);
            }
            return;
        };
        self.gateway_launch_pending = false;
        if !status.configured
            || (!status.gateway_update_pending
                && (status.is_stopped() || status.gateway_version.as_deref() == Some(APP_VERSION)))
        {
            self.gateway_update_after = None;
            return;
        }
        // Installation of an unattended update still requires the existing idle
        // window. Once applied, restart the old managed gateway immediately.
        let ready = !status.is_stopped()
            && status
                .gateway_version
                .as_deref()
                .is_some_and(|v| is_newer(APP_VERSION, v));
        if Instant::now() < retry_after || !(ready || status.gateway_update_pending) {
            return;
        }
        self.gateway_update_after = Some(Instant::now() + GATEWAY_UPDATE_RETRY_INTERVAL);
        let change = Change::new(
            rust_i18n::t!("settings.restart_label"),
            ["service", "ensure", "--after-update", "--json"],
        );
        let attempt = self.run(change, cx);
        let next_change = self.next_change;
        cx.spawn(async move |this, cx| {
            if attempt.await.is_ok() {
                this.update(cx, |store, _cx| {
                    // A no-op (e.g. an independent foreground gateway) also
                    // finishes this attempt. A new user action wins.
                    if store.next_change == next_change {
                        store.gateway_update_after = None;
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    fn start_gateway_at_launch(&self, cx: &mut Context<Self>) {
        let cli = self.cli.clone();
        let next_change = self.next_change;
        let background = self.background;
        let first_setup = self.gateway_configured_at_launch == Some(false);
        let launch = cli_thread(move || {
            if background {
                let status =
                    cli.query::<Autostart>(&["service", "autostart", "status", "--json"])?;
                return Ok(status.enabled.then(|| {
                    Change::new(
                        rust_i18n::t!("panel.start_label"),
                        ["service", "ensure", "--json"],
                    )
                }));
            }
            if first_setup {
                match startup::should_enable_gateway_at_login() {
                    Ok(true) => {
                        return Ok(Some(Change::new(
                            rust_i18n::t!("settings.autostart"),
                            ["service", "autostart", "enable", "--json"],
                        )));
                    }
                    Ok(false) => {}
                    Err(error) => eprintln!("cannot inspect gateway login preferences: {error:#}"),
                }
            }
            Ok(Some(Change::new(
                rust_i18n::t!("panel.start_label"),
                ["service", "ensure", "--json"],
            )))
        });
        cx.spawn(async move |this, cx| match launch.await {
            Ok(Some(change)) => {
                if let Ok(Some(task)) = this.update(cx, |store, cx| {
                    // A user action queued while checking preferences takes precedence.
                    (store.next_change == next_change && store.background == background)
                        .then(|| store.run(change, cx))
                }) && let Err(error) = task.await
                {
                    eprintln!("cannot start gateway at app launch: {error}");
                }
            }
            Ok(None) => {}
            Err(error) => eprintln!("cannot read gateway autostart status: {error}"),
        })
        .detach();
    }

    pub fn refresh_providers(&mut self, cx: &mut Context<Self>) {
        if !self.providers.begin() {
            return;
        }
        let cli = self.cli.clone();
        cx.spawn(async move |this, cx| {
            let result =
                cli_thread(move || cli.query::<ProviderList>(&["provider", "list", "--json"]))
                    .await;
            let mut favicon_targets = Vec::new();
            this.update(cx, |store, cx| {
                let changed = match &result {
                    Ok(providers) => {
                        if store.interface.value.is_some() {
                            favicon_targets = crate::favicon::collect_missing(&providers.providers);
                        }
                        store.providers.value.as_ref() != Some(providers)
                            || store.providers.error.is_some()
                    }
                    Err(error) => store.providers.error.as_deref() != Some(error.message.as_str()),
                };
                let reindex = changed && result.is_ok();
                let refresh_again = store.providers.finish(result);
                if reindex {
                    store.reindex_orders();
                }
                if refresh_again {
                    store.refresh_providers(cx);
                }
                if let Some((id, _)) = store.visible_pin()
                    && let Some(list) = &store.providers.value
                {
                    if !list.providers.iter().any(|p| p.enabled && p.id == *id) {
                        store.last_pin_refresh = None;
                    } else if store.last_pin_refresh.is_none() {
                        store.refresh_quota(&id.clone(), cx);
                    }
                }
                if changed {
                    cx.notify();
                }
            })
            .ok();
            if !favicon_targets.is_empty() {
                let updated = cli_thread(move || Ok(crate::favicon::fetch_batch(favicon_targets)))
                    .await
                    .unwrap_or(false);
                if updated {
                    this.update(cx, |_, cx| {
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    fn refresh_interface(&mut self, cx: &mut Context<Self>) {
        if !self.interface.begin() {
            return;
        }
        let cli = self.cli.clone();
        cx.spawn(async move |this, cx| {
            let mut result =
                cli_thread(move || cli.query::<Interface>(&["interface", "--json"])).await;
            if let Ok(interface) = &mut result
                && let Some(account) = interface
                    .provider_catalog
                    .presets
                    .iter_mut()
                    .find(|p| p.id == "openai")
            {
                account.display_name = rust_i18n::t!("connection.chatgpt_oauth").to_string();
            }
            this.update(cx, |store, cx| {
                if let Ok(interface) = &result {
                    crate::favicon::set_state_dir(&interface.paths.state);
                    if store.providers.value.is_some() && !store.providers.loading {
                        store.refresh_providers(cx);
                    }
                }
                if store.interface.finish(result) {
                    store.refresh_interface(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The tray and visible overview share a single local read per quota
    /// interval. A failed read must not turn the last good counts into zero.
    pub(crate) fn check_relay_activity(&mut self, cx: &mut Context<Self>) {
        if self.preview
            || self.checking_relays
            || self
                .last_relay_check
                .is_some_and(|at| at.elapsed() < QUOTA_REFRESH_INTERVAL)
            || !self
                .providers
                .value
                .as_ref()
                .is_some_and(|list| list.providers.iter().any(|p| p.enabled && p.remote_relay))
        {
            return;
        }
        self.last_relay_check = Some(Instant::now());
        self.checking_relays = true;
        let cli = self.cli.clone();
        cx.spawn(async move |this, cx| {
            // Plain usage reads the local gateway. Only "remote usage" crosses
            // the tunnel. Group its published <gateway>/<child> rows by host.
            let result =
                cli_thread(move || cli.query::<Vec<UsageCount>>(&["usage", "--json"])).await;
            this.update(cx, |store, cx| {
                store.checking_relays = false;
                let Ok(rows) = result else { return };
                let Some(list) = &store.providers.value else {
                    return;
                };
                let mut counts: BTreeMap<_, _> = list
                    .providers
                    .iter()
                    .filter(|p| p.enabled && p.remote_relay)
                    .map(|p| (p.id.clone(), 0_u64))
                    .collect();
                for row in rows {
                    let id = row
                        .provider_id
                        .split_once('/')
                        .map_or(row.provider_id.as_str(), |(host, _)| host);
                    if let Some(count) = counts.get_mut(id) {
                        *count = count.saturating_add(row.request_count);
                    }
                }
                let changed: Vec<_> = counts
                    .iter()
                    .filter(|(id, count)| {
                        store.relay_counts.get(*id).is_some_and(|old| old != *count)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                store.relay_counts = counts;
                if let Some((id, _)) = store.visible_pin()
                    && changed.contains(id)
                {
                    store.refresh_dirty_relay(&id.clone(), cx);
                }
                if !changed.is_empty() {
                    cx.emit(RelayUsageChanged(changed));
                }
            })
            .ok();
        })
        .detach();
    }

    /// The running request can predate the turn we just observed. Coalesce
    /// such invalidations into one more read, even when activity then stops.
    pub(crate) fn refresh_dirty_relay(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(snapshot) = self.quotas.get_mut(id).filter(|s| s.loading) {
            snapshot.stale = true;
        } else {
            self.refresh_quota(id, cx);
        }
    }

    pub fn refresh_quota(&mut self, provider_id: &str, cx: &mut Context<Self>) {
        if self.providers.value.as_ref().is_some_and(|list| {
            list.providers
                .iter()
                .any(|p| p.id == provider_id && p.remote_relay)
        }) {
            self.check_relay_activity(cx);
        }
        if self
            .pinned_quota
            .as_ref()
            .is_some_and(|(id, _)| id == provider_id)
        {
            self.last_pin_refresh = Some(Instant::now());
        }
        let snapshot = self.quotas.entry(provider_id.to_owned()).or_default();
        // Quota reads are remote and slow; an in-flight one is not repeated.
        if snapshot.loading {
            return;
        }
        snapshot.loading = true;
        cx.notify();
        let cli = self.cli.clone();
        let id = provider_id.to_owned();
        cx.spawn(async move |this, cx| {
            let query_id = id.clone();
            let result = cli_thread(move || {
                cli.query::<Vec<QuotaEntry>>(&["quota", "--provider", &query_id, "--json"])
            })
            .await;
            this.update(cx, |store, cx| {
                if store.quotas.entry(id.clone()).or_default().finish(result)
                    && store.providers.value.as_ref().is_some_and(|list| {
                        list.providers
                            .iter()
                            .any(|p| p.id == id && p.enabled && p.remote_relay)
                    })
                {
                    store.refresh_quota(&id, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Queues a change. Snapshots reload afterwards whether or not it
    /// succeeded, because a failure may still have committed part of it.
    pub fn run(
        &mut self,
        change: Change,
        cx: &mut Context<Self>,
    ) -> Task<Result<String, CliError>> {
        if self.preview {
            return Task::ready(Err(CliError::new(rust_i18n::t!("usage.preview_read_only"))));
        }
        if change
            .args
            .first()
            .is_some_and(|command| command == "service")
            && matches!(
                change.args.get(1).map(String::as_str),
                Some("stop" | "restart")
            )
        {
            self.gateway_launch_pending = false;
            self.gateway_update_after = None;
        }
        let cli = self.cli.clone();
        let label = change.label.clone();
        let change_id = self.next_change;
        self.next_change += 1;
        self.running.push((change_id, label.clone(), None));
        cx.notify();
        let (progress_sender, progress_receiver) = smol::channel::unbounded::<String>();
        let progress: Progress = Arc::new(move |line| {
            let _ = progress_sender.try_send(line);
        });
        cx.spawn(async move |this, cx| {
            let progress_task = {
                let this = this.clone();
                cx.spawn(async move |cx| {
                    while let Ok(line) = progress_receiver.recv().await {
                        let updated = this.update(cx, |store, cx| {
                            if let Some((_, _, detail)) =
                                store.running.iter_mut().find(|(id, _, _)| *id == change_id)
                            {
                                *detail = Some(line.into());
                                cx.notify();
                            }
                        });
                        if updated.is_err() {
                            break;
                        }
                    }
                })
            };
            let relocating = change
                .args
                .get(..2)
                .is_some_and(|args| args == ["config", "relocate"]);
            let result = cli_thread(move || {
                let result = cli.change(
                    &change.args,
                    &change.secrets,
                    change.apply,
                    change.repair_startup_on_denied,
                    Some(progress),
                );
                if result.is_ok()
                    && (change.args == ["service", "ensure", "--json"]
                        || change.args == ["service", "autostart", "enable", "--json"]
                        || change.args == ["service", "autostart", "disable", "--json"])
                    && let Err(error) = startup::remember_gateway_login_choice()
                {
                    eprintln!("cannot record gateway login preference: {error:#}");
                }
                result
            })
            .await;
            drop(progress_task);
            this.update(cx, |store, cx| {
                store.finish_change(change_id, cx);
                if relocating {
                    store.refresh_interface(cx);
                }
                cx.emit(StoreEvent::ChangeFinished {
                    label,
                    result: result.clone(),
                });
                cx.notify();
            })
            .ok();
            result
        })
    }

    fn finish_change(&mut self, change_id: u64, cx: &mut Context<Self>) {
        self.running.retain(|(id, _, _)| *id != change_id);
        self.revision += 1;
        self.refresh_status(cx);
        self.refresh_providers(cx);
    }
}

/// Runs a read-only CLI query off the main thread.
pub fn query<T: serde::de::DeserializeOwned + Send + 'static>(
    args: Vec<String>,
    cx: &App,
) -> Task<CliResult<T>> {
    let cli = Store::global(cx).read(cx).cli();
    let work = cli_thread(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cli.query::<T>(&args)
    });
    cx.background_spawn(work)
}

/// Runs CLI work on a plain OS thread. Executor threads carry a background
/// QoS that child processes inherit, which throttles the CLI on macOS.
pub(crate) fn cli_thread<T: Send + 'static>(
    work: impl FnOnce() -> CliResult<T> + Send + 'static,
) -> impl std::future::Future<Output = CliResult<T>> + Send + 'static {
    let (sender, receiver) = smol::channel::bounded(1);
    let spawned = std::thread::Builder::new()
        .name("codex-mixin-cli".into())
        .spawn(move || {
            let _ = sender.try_send(work());
        });
    async move {
        if let Err(error) = spawned {
            return Err(CliError::new(error.to_string()));
        }
        receiver
            .recv()
            .await
            .unwrap_or_else(|_| Err(CliError::new(rust_i18n::t!("cli.worker_stopped"))))
    }
}
