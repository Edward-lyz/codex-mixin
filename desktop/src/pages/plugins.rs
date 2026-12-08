//! Discovery and management for plugins exposed by the CLI.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_kit::component::skeleton::Skeleton;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, BoxShadow, Context, ElementId, Entity, Global, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, WeakEntity, Window, div,
    point, prelude::FluentBuilder as _, px, uniform_list,
};
use rust_i18n::t;

use super::{is_busy, placeholder};
use crate::cli::{CliError, CliResult};
use crate::console::{SHEET_INSET, SIDEBAR_WIDTH};
use crate::model::{
    NativeActionResult, NativeHealthRecord, NativeMarketEntry, NativePluginConfigView,
    NativePluginStatus, NativePluginSummary,
};
use crate::store::{Change, Snapshot, Store, query};
use crate::tr;
use crate::widgets::{Segmented, letter_logo_tile, page_header, pill};

mod native;

const CARD_MIN_WIDTH: f32 = 262.0;
const CARD_GAP: f32 = 10.0;
const SEARCH_DELAY: Duration = Duration::from_millis(350);
const KINDS: [&str; 6] = [
    "provider",
    "middleware",
    "observer",
    "probe",
    "agent",
    "tools",
];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Discover,
    Installed,
}

impl Global for Tab {}

struct FailedChange {
    error: SharedString,
    retry: Option<Change>,
}

enum CardAction {
    Install,
    Enable,
    Configure,
    Update,
    Installed,
}

impl CardAction {
    fn label(&self) -> SharedString {
        match self {
            Self::Install => tr!("plugins.install"),
            Self::Enable => tr!("plugins.enable"),
            Self::Configure => tr!("plugins.configure"),
            Self::Update => tr!("plugins.update"),
            Self::Installed => tr!("plugins.installed"),
        }
    }
}

pub struct PluginsPage {
    tab: Tab,
    status: Snapshot<NativePluginStatus>,
    market: Snapshot<Vec<NativeMarketEntry>>,
    market_search: Snapshot<(String, Vec<NativeMarketEntry>)>,
    market_search_request: Option<String>,
    market_search_error: Option<String>,
    search: Entity<InputState>,
    search_delay: Option<Task<()>>,
    kind: Entity<SelectState<SearchableVec<SharedString>>>,
    kind_index: usize,
    source: Entity<InputState>,
    direct_install_open: bool,
    credential_checks: BTreeMap<String, bool>,
    credential_task: Option<Task<()>>,
    running: Option<Option<String>>,
    changes: BTreeMap<Option<String>, FailedChange>,
    _subscriptions: Vec<Subscription>,
}

impl PluginsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("plugins.search_hint")));
        let source =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("plugins.source_hint")));
        let kind = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(
                    std::iter::once(tr!("plugins.all_kinds"))
                        .chain(KINDS.into_iter().map(kind_label))
                        .collect::<Vec<_>>(),
                ),
                Some(gpui_kit::component::IndexPath::default()),
                window,
                cx,
            )
        });
        let search_subscription = cx.subscribe(&search, |page, _, event, cx| match event {
            InputEvent::Change => page.search_changed(cx),
            InputEvent::PressEnter { .. } => {
                page.search_delay = None;
                page.search_market(cx);
            }
            _ => {}
        });
        let kind_subscription = cx.subscribe(&kind, |page, state, _: &SelectEvent<_>, cx| {
            page.kind_index = state
                .read(cx)
                .selected_index(cx)
                .map_or(0, |index| index.row);
            cx.notify();
        });
        let source_subscription = cx.subscribe(&source, |_, _, _: &InputEvent, cx| cx.notify());
        let store_subscription = cx.observe(&Store::global(cx), |_, _, cx| cx.notify());
        let mut page = Self {
            tab: cx.try_global::<Tab>().copied().unwrap_or_default(),
            status: Snapshot::default(),
            market: Snapshot::default(),
            market_search: Snapshot::default(),
            market_search_request: None,
            market_search_error: None,
            search,
            search_delay: None,
            kind,
            kind_index: 0,
            source,
            direct_install_open: false,
            credential_checks: BTreeMap::new(),
            credential_task: None,
            running: None,
            changes: BTreeMap::new(),
            _subscriptions: vec![
                search_subscription,
                kind_subscription,
                source_subscription,
                store_subscription,
            ],
        };
        page.reload_status(cx);
        page.load_market(cx);
        page
    }

    pub fn reload_status(&mut self, cx: &mut Context<Self>) {
        if !self.status.begin() {
            return;
        }
        let work = query(
            ["plugin", "status", "--json"].map(str::to_owned).to_vec(),
            cx,
        );
        cx.spawn(async move |view, cx| {
            let result = work.await;
            let success = result.is_ok();
            let _ = view.update(cx, |page, cx| {
                if page.status.finish(result) {
                    page.reload_status(cx);
                } else if success {
                    page.check_credentials(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn check_credentials(&mut self, cx: &mut Context<Self>) {
        let checks: Vec<_> = self
            .installed()
            .iter()
            .filter_map(|plugin| {
                let keys: Vec<_> = plugin
                    .manifest
                    .settings_schema
                    .iter()
                    .filter(|field| field.kind == "secret" && field.required)
                    .map(|field| field.key.clone())
                    .collect();
                (!keys.is_empty()).then(|| (plugin.id.clone(), keys))
            })
            .collect();
        let ids: BTreeSet<_> = checks.iter().map(|(id, _)| id.as_str()).collect();
        self.credential_checks
            .retain(|id, _| ids.contains(id.as_str()));
        self.credential_task = Some(cx.spawn(async move |view, cx| {
            for (id, keys) in checks {
                let work = cx.update(|cx| config_query(&id, cx));
                let result = work.await;
                let updated = view.update(cx, |page, cx| {
                    if let Ok(config) = result {
                        page.credential_checks.insert(
                            id,
                            keys.iter()
                                .any(|key| !config.configured_secrets.contains(key)),
                        );
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        }));
    }

    fn load_market(&mut self, cx: &mut Context<Self>) {
        if !self.market.begin() {
            return;
        }
        let work = query(
            ["plugin", "market", "--limit=100", "--json"]
                .map(str::to_owned)
                .to_vec(),
            cx,
        );
        cx.spawn(async move |view, cx| {
            let result = work.await;
            let _ = view.update(cx, |page, cx| {
                if page.market.finish(result) {
                    page.load_market(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn search_changed(&mut self, cx: &mut Context<Self>) {
        self.market_search_request = None;
        self.market_search_error = None;
        self.search_delay = if self.search.read(cx).value().trim().chars().count() >= 2 {
            Some(cx.spawn(async move |view, cx| {
                cx.background_executor().timer(SEARCH_DELAY).await;
                let _ = view.update(cx, |page, cx| {
                    page.search_delay = None;
                    if page.tab == Tab::Discover {
                        page.search_market(cx);
                    }
                    cx.notify();
                });
            }))
        } else {
            None
        };
        cx.notify();
    }

    fn search_market(&mut self, cx: &mut Context<Self>) {
        let term = self.search.read(cx).value().trim().to_owned();
        if self.tab != Tab::Discover || term.chars().count() < 2 || term.len() > 256 {
            return;
        }
        self.market_search_request = Some(term.clone());
        self.market_search_error = None;
        self.start_market_search(term, cx);
    }

    fn start_market_search(&mut self, term: String, cx: &mut Context<Self>) {
        if self.market_search.loading {
            return;
        }
        self.market_search.begin();
        let work = query(
            [
                "plugin".into(),
                "market".into(),
                format!("--query={term}"),
                "--limit=100".into(),
                "--json".into(),
            ]
            .to_vec(),
            cx,
        );
        cx.spawn(async move |view, cx| {
            let result = work.await;
            let _ = view.update(cx, |page, cx| {
                let requested = page.market_search_request.clone();
                if requested.as_deref() == Some(term.as_str()) {
                    page.market_search_error = result.as_ref().err().map(|_| term.clone());
                    let _ = page
                        .market_search
                        .finish(result.map(|entries| (term, entries)));
                } else {
                    page.market_search.loading = false;
                    if let Some(next) = requested {
                        page.start_market_search(next, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh_market(&mut self, cx: &mut Context<Self>) {
        self.load_market(cx);
        self.search_market(cx);
    }

    fn installed(&self) -> &[NativePluginSummary] {
        self.status
            .value
            .as_ref()
            .map_or(&[], |status| status.plugins.as_slice())
    }

    fn market_entries(&self, cx: &App) -> impl Iterator<Item = &NativeMarketEntry> {
        let input = self.search.read(cx).value();
        let term = input.trim();
        let remote = self
            .market_search
            .value
            .as_ref()
            .filter(|(key, _)| key == term)
            .map_or(&[][..], |(_, entries)| entries.as_slice());
        remote
            .iter()
            .chain(self.market.value.as_deref().unwrap_or_default())
    }

    fn market_entry(&self, id: &str, cx: &App) -> Option<&NativeMarketEntry> {
        self.market_entries(cx)
            .find(|entry| entry.id == id)
            .or_else(|| {
                self.market_search
                    .value
                    .as_ref()
                    .and_then(|(_, entries)| entries.iter().find(|entry| entry.id == id))
            })
    }

    fn card_action(&self, entry: &NativeMarketEntry) -> CardAction {
        let installed = self.installed().iter().find(|plugin| plugin.id == entry.id);
        if installed.is_none() && (self.status.value.is_some() || !entry.installed) {
            return CardAction::Install;
        }
        if !installed.map_or(entry.enabled, |plugin| plugin.enabled) {
            return CardAction::Enable;
        }
        if self.credential_checks.get(&entry.id) == Some(&true) {
            return CardAction::Configure;
        }
        if installed
            .map(|plugin| plugin.version.as_str())
            .or(entry.installed_version.as_deref())
            .is_some_and(|version| crate::updater::is_newer(&entry.version, version))
        {
            return CardAction::Update;
        }
        CardAction::Installed
    }

    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        cx.set_global(tab);
        if tab == Tab::Discover && self.search_delay.is_none() {
            self.search_market(cx);
        }
        cx.notify();
    }

    fn run_change(&mut self, target: Option<String>, change: Change, cx: &mut Context<Self>) {
        if let Some(task) = self.apply_change(target, change, cx) {
            task.detach();
        }
    }

    fn apply_change(
        &mut self,
        target: Option<String>,
        change: Change,
        cx: &mut Context<Self>,
    ) -> Option<Task<CliResult<String>>> {
        if self.running.is_some() || is_busy(cx) {
            return None;
        }
        let is_action = matches!(
            change.args.get(1).map(String::as_str),
            Some("action" | "probe")
        );
        let is_config = change
            .args
            .get(1)
            .is_some_and(|command| command == "config");
        let retry = (!is_config && change.secrets.is_empty())
            .then(|| Change::new(change.label.clone(), change.args.clone()));
        self.changes.remove(&target);
        self.running = Some(target.clone());
        let work = Store::global(cx).update(cx, |store, cx| store.run(change, cx));
        Some(cx.spawn(async move |view, cx| {
            let result = if is_action {
                work.await.and_then(|output| {
                    let action: NativeActionResult =
                        serde_json::from_str(&output).map_err(|error| {
                            CliError::new(t!(
                                "cli.invalid_json",
                                command = "plugin",
                                error = error.to_string()
                            ))
                        })?;
                    if action.ok {
                        Ok(output)
                    } else {
                        Err(CliError::new(action.message))
                    }
                })
            } else {
                work.await
            };
            let _ = view.update(cx, |page, cx| {
                page.running = None;
                if target.is_none() && result.is_ok() {
                    page.direct_install_open = false;
                }
                if let Err(error) = &result {
                    page.changes.insert(
                        target,
                        FailedChange {
                            error: error.message.clone().into(),
                            retry: retry.filter(|_| error.committed != Some(true)),
                        },
                    );
                }
                page.reload_status(cx);
                if !is_action {
                    page.refresh_market(cx);
                }
                cx.notify();
            });
            result
        }))
    }

    fn change_error(
        &self,
        target: Option<String>,
        weak: WeakEntity<Self>,
        cx: &App,
    ) -> Option<AnyElement> {
        let failure = self.changes.get(&target)?;
        let retry = failure
            .retry
            .as_ref()
            .map(|retry| (retry.label.clone(), retry.args.clone()));
        let button = retry.map(|(label, args)| {
            Button::new(ElementId::Name(
                format!("plugin-retry-{}", target.as_deref().unwrap_or("source")).into(),
            ))
            .small()
            .ghost()
            .label(t!("plugins.retry"))
            .disabled(is_busy(cx))
            .on_click(move |_, _, cx| {
                let _ = weak.update(cx, |page, cx| {
                    page.run_change(target.clone(), Change::new(label.clone(), args.clone()), cx)
                });
            })
        });
        Some(feedback(failure.error.clone(), cx.theme().colors.danger, button).into_any_element())
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let installed_label = self.status.value.as_ref().map_or_else(
            || tr!("plugins.installed"),
            |status| tr!("plugins.installed_count", count = status.plugins.len()),
        );
        let busy = is_busy(cx);
        let direct_busy = self.running.as_ref() == Some(&None);
        let source = self.source.read(cx).value();
        let label = if direct_busy {
            tr!("plugins.working")
        } else {
            tr!("plugins.install")
        };
        v_flex()
            .px_6()
            .gap_3()
            .child(page_header(
                IconName::Puzzle,
                t!("console.page.plugins"),
                None,
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("plugins-install-source")
                            .outline()
                            .small()
                            .icon(IconName::Plus)
                            .label(t!("plugins.install_from_source"))
                            .disabled(busy)
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.direct_install_open = !page.direct_install_open;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("plugins-refresh")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label(t!("plugins.refresh"))
                            .disabled(busy)
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.reload_status(cx);
                                page.refresh_market(cx);
                            })),
                    ),
                cx,
            ))
            .when(self.direct_install_open, |toolbar| {
                toolbar.child(
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .child(Input::new(&self.source).small().disabled(busy)),
                                )
                                .child(
                                    Button::new("plugins-direct-install")
                                        .small()
                                        .primary()
                                        .label(label)
                                        .loading(direct_busy)
                                        .disabled(busy || source.trim().is_empty())
                                        .on_click(cx.listener(|page, _, _, cx| {
                                            let source =
                                                page.source.read(cx).value().trim().to_owned();
                                            page.run_change(
                                                None,
                                                Change::new(
                                                    t!("plugins.install"),
                                                    [
                                                        "plugin".into(),
                                                        "install".into(),
                                                        format!("--source={source}"),
                                                        "--json".into(),
                                                    ],
                                                ),
                                                cx,
                                            );
                                        })),
                                ),
                        )
                        .children(self.change_error(None, cx.weak_entity(), cx)),
                )
            })
            .when(
                self.status
                    .value
                    .as_ref()
                    .is_some_and(|status| !status.node_available),
                |toolbar| {
                    toolbar.child(feedback(tr!("plugins.node_missing"), colors.warning, None))
                },
            )
            .when_some(self.status.error.clone(), |toolbar, error| {
                toolbar.child(feedback(
                    error,
                    colors.danger,
                    Some(
                        Button::new("plugins-retry-status")
                            .small()
                            .ghost()
                            .label(t!("plugins.retry"))
                            .disabled(self.status.loading)
                            .on_click(cx.listener(|page, _, _, cx| page.reload_status(cx))),
                    ),
                ))
            })
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        Segmented::new("plugins-tabs")
                            .items([tr!("plugins.discover"), installed_label])
                            .selected(usize::from(self.tab == Tab::Installed))
                            .on_change(cx.listener(|page, selected, _, cx| {
                                page.set_tab(
                                    if *selected == 0 {
                                        Tab::Discover
                                    } else {
                                        Tab::Installed
                                    },
                                    cx,
                                );
                            })),
                    )
                    .child(div().flex_1())
                    .child(Select::new(&self.kind).small().w(px(125.0)))
                    .child(
                        div().w(px(215.0)).child(
                            Input::new(&self.search)
                                .small()
                                .prefix(Icon::new(IconName::Search).small()),
                        ),
                    ),
            )
    }

    fn visible_entries(&self, cx: &App) -> Vec<String> {
        let input = self.search.read(cx).value();
        let terms: Vec<_> = input.split_whitespace().map(str::to_lowercase).collect();
        let kind = self
            .kind_index
            .checked_sub(1)
            .and_then(|index| KINDS.get(index));
        let mut seen = BTreeSet::new();
        if self.tab == Tab::Installed {
            let mut plugins: Vec<_> = self
                .installed()
                .iter()
                .filter(|plugin| {
                    matches_filter(
                        &terms,
                        kind,
                        &plugin.kinds,
                        [
                            &plugin.id,
                            &plugin.name,
                            &plugin.description,
                            plugin.description_zh.as_deref().unwrap_or(""),
                        ],
                    )
                })
                .collect();
            plugins.sort_by_cached_key(|plugin| plugin.name.to_lowercase());
            return plugins
                .into_iter()
                .map(|plugin| plugin.id.clone())
                .collect();
        }
        self.market_entries(cx)
            .filter(|entry| {
                seen.insert(&entry.id)
                    && matches_filter(
                        &terms,
                        kind,
                        &entry.kinds,
                        [
                            &entry.id,
                            &entry.name,
                            &entry.description,
                            entry.description_zh.as_deref().unwrap_or(""),
                            entry.author.as_deref().unwrap_or(""),
                        ],
                    )
            })
            .map(|entry| entry.id.clone())
            .collect()
    }

    fn market_feedback(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.tab != Tab::Discover {
            return None;
        }
        let colors = cx.theme().colors;
        let term = self.search.read(cx).value().trim().to_owned();
        if term.len() > 256 {
            return Some(
                feedback(tr!("plugins.query_too_long"), colors.warning, None).into_any_element(),
            );
        }
        let search_error = self.market_search_error.as_deref() == Some(term.as_str());
        let error = if search_error {
            self.market_search.error.clone()
        } else {
            self.market.error.clone()
        }?;
        Some(
            feedback(
                self.status.value.as_ref().map_or_else(
                    || tr!("plugins.market_error", error = error),
                    |status| {
                        tr!(
                            "plugins.market_error_source",
                            error = error,
                            url = status.market_url
                        )
                    },
                ),
                colors.danger,
                Some(
                    Button::new("plugin-retry-market")
                        .small()
                        .ghost()
                        .label(t!("plugins.retry"))
                        .disabled(self.market.loading || self.market_search.loading)
                        .on_click(cx.listener(|page, _, _, cx| page.refresh_market(cx))),
                ),
            )
            .into_any_element(),
        )
    }

    fn loading_placeholder(
        &self,
        width: f32,
        columns: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        v_flex()
            .px_6()
            .gap_2()
            .children((0..2).map(|row| {
                h_flex()
                    .gap(px(CARD_GAP))
                    .children((0..columns).map(move |column| {
                        v_flex()
                            .id(("plugin-skeleton", row * columns + column))
                            .w(px(width))
                            .h(px(154.0))
                            .px_3()
                            .py_3()
                            .gap_2()
                            .rounded_xl()
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.secondary)
                            .child(Skeleton::new().size_9().rounded_lg())
                            .child(Skeleton::new().w_32().h_3())
                            .child(Skeleton::new().w_48().h_3())
                    }))
            }))
            .into_any_element()
    }

    fn render_card(
        &self,
        entry: &NativeMarketEntry,
        width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        let id = entry.id.clone();
        let detail_id = id.clone();
        let action_id = id.clone();
        let action = self.card_action(entry);
        let pending = self.running.as_ref().and_then(|id| id.as_ref()) == Some(&id);
        let focus_id = ElementId::Name(format!("plugin-card-focus-{id}").into());
        let focus = window
            .use_keyed_state(focus_id, cx, |_, cx| cx.focus_handle().tab_stop(true))
            .read(cx)
            .clone();
        let shadow = BoxShadow {
            color: colors.foreground.opacity(0.07),
            offset: point(px(0.0), px(4.0)),
            blur_radius: px(14.0),
            spread_radius: px(0.0),
            inset: false,
        };
        let card_id = id.clone();
        let failure = self.changes.get(&Some(id.clone()));
        let keyboard_id = id.clone();
        v_flex()
            .id(ElementId::Name(format!("plugin-card-{id}").into()))
            .track_focus(&focus)
            .tab_stop(true)
            .w(px(width))
            .h(px(155.0))
            .px(px(13.0))
            .py(px(11.0))
            .gap_2()
            .rounded(px(12.0))
            .border_1()
            .border_color(colors.border)
            .bg(colors.secondary)
            .hover(move |style| {
                style
                    .border_color(colors.muted_foreground.opacity(0.42))
                    .shadow(vec![shadow.clone()])
            })
            .focus_visible(move |card| {
                card.border_color(colors.primary).shadow(vec![BoxShadow {
                    color: colors.primary.opacity(0.26),
                    offset: point(px(0.0), px(0.0)),
                    blur_radius: px(0.0),
                    spread_radius: px(3.0),
                    inset: false,
                }])
            })
            .cursor_pointer()
            .on_click(
                cx.listener(move |page, _, window, cx| page.open_detail(&card_id, window, cx)),
            )
            .on_key_down(
                cx.listener(move |page, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if focus.is_focused(window)
                        && matches!(event.keystroke.key.as_str(), "enter" | "space")
                    {
                        page.open_detail(&keyboard_id, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(letter_logo_tile(&entry.name, cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_semibold()
                                    .truncate()
                                    .child(entry.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(colors.muted_foreground)
                                    .truncate()
                                    .child(entry.author.as_ref().map_or_else(
                                        || entry.id.clone(),
                                        |author| format!("{author} \u{b7} {}", entry.id),
                                    )),
                            ),
                    ),
            )
            .child(
                div()
                    .h(px(35.0))
                    .text_size(px(12.0))
                    .line_height(px(17.4))
                    .text_color(if failure.is_some() {
                        colors.danger
                    } else {
                        colors.muted_foreground
                    })
                    .line_clamp(2)
                    .child(failure.map_or_else(
                        || localized_desc(&entry.description, entry.description_zh.as_deref()),
                        |failure| failure.error.clone(),
                    )),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .overflow_hidden()
                            .children(entry.kinds.iter().take(1).map(|kind| {
                                pill(kind_label(kind), colors.primary)
                                    .h(px(17.0))
                                    .py_0()
                                    .line_height(px(17.0))
                            }))
                            .when(width >= 285.0, |badges| {
                                badges.child(
                                    pill(runtime_label(&entry.runtime), colors.muted_foreground)
                                        .h(px(17.0))
                                        .py_0()
                                        .line_height(px(17.0)),
                                )
                            }),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("plugin-action-{detail_id}").into()))
                            .small()
                            .primary()
                            .label(if pending {
                                tr!("plugins.working")
                            } else {
                                action.label()
                            })
                            .loading(pending)
                            .disabled(matches!(action, CardAction::Installed) || is_busy(cx))
                            .on_click(cx.listener(move |page, _, window, cx| {
                                cx.stop_propagation();
                                match action {
                                    CardAction::Configure => {
                                        page.open_detail(&action_id, window, cx)
                                    }
                                    CardAction::Install | CardAction::Update => page.run_change(
                                        Some(action_id.clone()),
                                        Change::new(
                                            action.label(),
                                            [
                                                "plugin".into(),
                                                "install".into(),
                                                format!("--source={action_id}"),
                                                "--json".into(),
                                            ],
                                        ),
                                        cx,
                                    ),
                                    CardAction::Enable => page.run_change(
                                        Some(action_id.clone()),
                                        plugin_change(action.label(), "enable", &action_id),
                                        cx,
                                    ),
                                    CardAction::Installed => {}
                                }
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_installed_row(
        &self,
        plugin: &NativePluginSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        let id = plugin.id.clone();
        let row_id = id.clone();
        let keyboard_id = id.clone();
        let toggle_id = id.clone();
        let plugin_name = plugin.name.clone();
        let enabled = plugin.enabled;
        let toggle = if enabled {
            tr!("plugins.disable")
        } else {
            tr!("plugins.enable")
        };
        let busy = is_busy(cx) || self.running.is_some();
        let health = self
            .health(&id)
            .max_by_key(|record| (health_severity(&record.status), record.updated_at_ms));
        let missing = self.credential_checks.get(&id) == Some(&true);
        let failure = self.changes.get(&Some(id.clone()));
        let running = self.running.as_ref().and_then(|id| id.as_ref()) == Some(&id);
        let focus = window
            .use_keyed_state(format!("installed-plugin-focus-{id}"), cx, |_, cx| {
                cx.focus_handle().tab_stop(true)
            })
            .read(cx)
            .clone();
        h_flex()
            .id(ElementId::Name(format!("installed-plugin-row-{id}").into()))
            .track_focus(&focus)
            .tab_stop(true)
            .w_full()
            .min_h(px(54.0))
            .px_3()
            .py_2()
            .gap_3()
            .hover(move |row| row.bg(colors.secondary))
            .focus_visible(move |row| row.bg(colors.secondary))
            .cursor_pointer()
            .on_click(cx.listener(move |page, _, window, cx| page.open_detail(&row_id, window, cx)))
            .on_key_down(
                cx.listener(move |page, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if focus.is_focused(window)
                        && matches!(event.keystroke.key.as_str(), "enter" | "space")
                    {
                        page.open_detail(&keyboard_id, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(
                div()
                    .opacity(if enabled { 1.0 } else { 0.5 })
                    .child(letter_logo_tile(&plugin.name, cx)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(13.0))
                                    .font_semibold()
                                    .truncate()
                                    .child(plugin.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(colors.muted_foreground)
                                    .child(format!("v{}", plugin.version)),
                            )
                            .children(
                                plugin
                                    .kinds
                                    .iter()
                                    .map(|kind| pill(kind_label(kind), colors.muted_foreground)),
                            )
                            .when(!enabled, |row| {
                                row.child(pill(t!("plugins.disabled"), colors.muted_foreground))
                            })
                            .when(missing, |row| {
                                row.child(pill(t!("plugins.credentials_missing"), colors.warning))
                            })
                            .when_some(health, |row, health| {
                                row.child(health_badge(&health.status, cx))
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if failure.is_some() {
                                colors.danger
                            } else {
                                colors.muted_foreground
                            })
                            .truncate()
                            .child(failure.map_or_else(
                                || {
                                    health
                                        .filter(|record| health_severity(&record.status) > 0)
                                        .map_or_else(
                                            || {
                                                localized_desc(
                                                    &plugin.description,
                                                    plugin.description_zh.as_deref(),
                                                )
                                            },
                                            |record| record.summary.clone().into(),
                                        )
                                },
                                |failure| failure.error.clone(),
                            )),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .flex_none()
                    .child(
                        Button::new(ElementId::Name(
                            format!("installed-plugin-toggle-{id}").into(),
                        ))
                        .small()
                        .ghost()
                        .label(if running {
                            tr!("plugins.working")
                        } else {
                            toggle.clone()
                        })
                        .disabled(busy)
                        .on_click(cx.listener(move |page, _, _, cx| {
                            cx.stop_propagation();
                            let command = if enabled { "disable" } else { "enable" };
                            page.run_change(
                                Some(toggle_id.clone()),
                                plugin_change(toggle.clone(), command, &toggle_id),
                                cx,
                            );
                        })),
                    )
                    .child(
                        Button::new(ElementId::Name(
                            format!("installed-plugin-remove-{id}").into(),
                        ))
                        .small()
                        .ghost()
                        .label(t!("plugins.remove"))
                        .disabled(busy)
                        .on_click(cx.listener(move |_, _, window, cx| {
                            cx.stop_propagation();
                            Self::confirm_remove(
                                cx.weak_entity(),
                                id.clone(),
                                &plugin_name,
                                window,
                                cx,
                            );
                        })),
                    ),
            )
            .into_any_element()
    }

    fn confirm_remove(
        page: WeakEntity<Self>,
        id: String,
        name: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        let title = tr!("plugins.remove_title", name = name);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let page = page.clone();
            let id = id.clone();
            dialog
                .title(title.clone())
                .description(tr!("plugins.remove_confirm"))
                .confirm()
                .ok_text(t!("plugins.remove"))
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(t!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    let _ = page.update(cx, |page, cx| {
                        page.run_change(
                            Some(id.clone()),
                            plugin_change(t!("plugins.remove"), "remove", &id),
                            cx,
                        );
                    });
                    true
                })
        });
    }

    fn health<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a NativeHealthRecord> {
        self.status
            .value
            .iter()
            .flat_map(|status| status.health.iter())
            .filter(move |record| record.plugin_id == id)
    }
}

impl Render for PluginsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = f32::from(window.viewport_size().width) - SIDEBAR_WIDTH - SHEET_INSET - 50.0;
        let columns = (((width + CARD_GAP) / (CARD_MIN_WIDTH + CARD_GAP)).floor() as usize).max(1);
        let card_width =
            ((width - CARD_GAP * (columns - 1) as f32) / columns as f32).max(CARD_MIN_WIDTH);
        let ids = self.visible_entries(cx);
        let count = ids.len();
        let has_filter = !self.search.read(cx).value().trim().is_empty() || self.kind_index != 0;
        let discover = self.tab == Tab::Discover;
        let is_loading = if discover {
            self.market.value.is_none() && self.market.loading
                || self.market_search.loading
                || self.search_delay.is_some()
        } else {
            self.status.value.is_none() && self.status.loading
        };
        let body = if count == 0 && is_loading {
            self.loading_placeholder(card_width, if discover { columns } else { 1 }, cx)
        } else if count == 0 {
            let title = match (discover, has_filter, self.status.value.is_some()) {
                (_, true, _) => tr!("plugins.no_results"),
                (true, _, _) if self.market.error.is_some() => tr!("plugins.market_unavailable"),
                (true, _, _) => tr!("plugins.empty_market"),
                (false, _, true) => tr!("plugins.none_installed"),
                (false, _, false) => tr!("plugins.status_unavailable"),
            };
            let button = if has_filter {
                Some(
                    Button::new("plugins-clear-filter")
                        .outline()
                        .small()
                        .label(t!("plugins.show_all"))
                        .on_click(cx.listener(|page, _, window, cx| {
                            page.search
                                .update(cx, |state, cx| state.set_value("", window, cx));
                            page.kind.update(cx, |state, cx| {
                                state.set_selected_index(
                                    Some(gpui_kit::component::IndexPath::default()),
                                    window,
                                    cx,
                                )
                            });
                            page.kind_index = 0;
                            page.search_changed(cx);
                        })),
                )
            } else if !discover && self.status.value.is_some() {
                Some(
                    Button::new("plugins-discover-empty")
                        .outline()
                        .small()
                        .label(t!("plugins.discover"))
                        .on_click(cx.listener(|page, _, _, cx| page.set_tab(Tab::Discover, cx))),
                )
            } else {
                None
            };
            placeholder(
                if has_filter {
                    IconName::Search
                } else {
                    IconName::Puzzle
                },
                title,
                None,
                button,
                cx,
            )
            .into_any_element()
        } else if discover {
            uniform_list(
                "plugin-discover-grid",
                count.div_ceil(columns),
                cx.processor(move |page, range: std::ops::Range<usize>, window, cx| {
                    range
                        .map(|row| {
                            h_flex()
                                .w_full()
                                .px_6()
                                .pt(px(4.0))
                                .pb(px(6.0))
                                .gap(px(CARD_GAP))
                                .children(ids.iter().skip(row * columns).take(columns).filter_map(
                                    |id| {
                                        page.market_entry(id, cx).map(|entry| {
                                            page.render_card(entry, card_width, window, cx)
                                        })
                                    },
                                ))
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .size_full()
            .into_any_element()
        } else {
            div()
                .id("plugin-installed-list")
                .size_full()
                .px_6()
                .overflow_y_scroll()
                .child(
                    v_flex()
                        .w_full()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().colors.border)
                        .overflow_hidden()
                        .children(ids.iter().enumerate().filter_map(|(index, id)| {
                            let plugin = self.installed().iter().find(|plugin| &plugin.id == id)?;
                            Some(
                                div()
                                    .w_full()
                                    .when(index > 0, |row| {
                                        row.border_t_1().border_color(cx.theme().colors.border)
                                    })
                                    .child(self.render_installed_row(plugin, window, cx)),
                            )
                        })),
                )
                .into_any_element()
        };
        v_flex()
            .size_full()
            .pt_2()
            .pb_3()
            .gap_3()
            .child(self.render_toolbar(cx))
            .when_some(self.market_feedback(cx), |page, error| {
                page.child(div().px_6().child(error))
            })
            .child(div().w_full().flex_1().min_h_0().child(body))
    }
}

fn matches_filter<const N: usize>(
    terms: &[String],
    kind: Option<&&str>,
    kinds: &[String],
    fields: [&str; N],
) -> bool {
    kind.is_none_or(|wanted| kinds.iter().any(|kind| kind == *wanted))
        && terms.iter().all(|term| {
            fields
                .iter()
                .any(|field| field.to_lowercase().contains(term))
        })
}

fn config_query(id: &str, cx: &App) -> Task<CliResult<NativePluginConfigView>> {
    query(
        vec![
            "plugin".into(),
            "config".into(),
            "get".into(),
            format!("--id={id}"),
            "--json".into(),
        ],
        cx,
    )
}

fn plugin_change(label: impl Into<SharedString>, command: &str, id: &str) -> Change {
    Change::new(
        label,
        [
            "plugin".into(),
            command.into(),
            format!("--id={id}"),
            "--json".into(),
        ],
    )
}

fn localized_desc(en: &str, zh: Option<&str>) -> SharedString {
    if rust_i18n::locale().starts_with("zh")
        && let Some(zh) = zh.filter(|text| !text.is_empty())
    {
        return zh.to_owned().into();
    }
    en.to_owned().into()
}

fn kind_label(kind: &str) -> SharedString {
    match kind {
        "provider" => tr!("plugins.kind_provider"),
        "middleware" => tr!("plugins.kind_middleware"),
        "observer" => tr!("plugins.kind_observer"),
        "probe" => tr!("plugins.kind_probe"),
        "agent" => tr!("plugins.kind_agent"),
        "tools" => tr!("plugins.kind_tools"),
        _ => kind.to_owned().into(),
    }
}

fn runtime_label(runtime: &str) -> SharedString {
    match runtime {
        "declarative" => tr!("plugins.runtime_declarative"),
        "node_stdio" => tr!("plugins.runtime_node"),
        _ => runtime.to_owned().into(),
    }
}

fn health_severity(status: &str) -> u8 {
    match status {
        "healthy" => 0,
        "degraded" => 1,
        "suspected_substitution" => 2,
        "rate_limited" => 3,
        _ => 4,
    }
}

fn health_badge(status: &str, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors;
    let (label, color) = match status {
        "healthy" => (tr!("plugins.health_healthy"), colors.success),
        "degraded" => (tr!("plugins.health_degraded"), colors.warning),
        "suspected_substitution" => (tr!("plugins.health_substitution"), colors.warning),
        "rate_limited" => (tr!("plugins.health_rate_limited"), colors.warning),
        "error" => (tr!("plugins.health_error"), colors.danger),
        _ => (status.to_owned().into(), colors.muted_foreground),
    };
    pill(label, color)
}

fn feedback(message: SharedString, color: Hsla, action: Option<Button>) -> impl IntoElement {
    h_flex()
        .w_full()
        .px_3()
        .py_2()
        .gap_2()
        .rounded_lg()
        .bg(color.opacity(0.08))
        .border_1()
        .border_color(color.opacity(0.24))
        .child(
            div()
                .flex_none()
                .child(Icon::new(IconName::Info).small().text_color(color)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .text_color(color)
                .child(message),
        )
        .children(action)
}
