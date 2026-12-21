//! Discovery and management for plugins exposed by the CLI.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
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
use crate::console::SIDEBAR_WIDTH;
use crate::model::{
    NativeActionResult, NativeHealthRecord, NativeMarketEntry, NativePlanScope,
    NativePluginActivation, NativePluginConfigView, NativePluginPlan, NativePluginStatus,
    NativePluginSummary,
};
use crate::store::{Change, Snapshot, Store, query};
use crate::tr;
use crate::widgets::{page_header, plugin_icon_tile};

mod native;

const CONTENT_MAX_WIDTH: f32 = 1040.0;
const CARD_MIN_WIDTH: f32 = 360.0;
const CARD_GAP: f32 = 14.0;
const CARD_HEIGHT: f32 = 148.0;
const PLAN_REVIEW_MAX_HEIGHT: f32 = 350.0;
const SEARCH_DELAY: Duration = Duration::from_millis(350);
static PLUGIN_GRANTS: LazyLock<BTreeMap<String, [String; 2]>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../panel/assets/plugin_grants.json"))
        .unwrap_or_default()
});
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

#[derive(Default)]
struct SeenPluginToasts(BTreeSet<String>);

impl Global for SeenPluginToasts {}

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

fn show_plan(
    plan: NativePluginPlan,
    source: String,
    target: Option<String>,
    update: bool,
    prior: Option<NativePluginActivation>,
    page: WeakEntity<PluginsPage>,
    window: &mut Window,
    cx: &mut App,
) {
    let label = if update {
        tr!("plugins.update")
    } else {
        tr!("plugins.install")
    };
    let (command, source_arg) = if update {
        ("update", format!("--id={source}"))
    } else {
        ("install", format!("--source={source}"))
    };
    let args = vec![
        "plugin".into(),
        command.into(),
        source_arg,
        "--json".into(),
        format!("--approve-plan={}", plan.plan_digest),
    ];
    let choices = Rc::new(RefCell::new(BTreeSet::new()));
    // Updates retain the previous grants. Expanding them requires a new choice.
    let use_login = Rc::new(Cell::new(!update));
    let expanded = Rc::new(Cell::new(false));
    // Show only the actions covered by this plan, using the button labels
    // from the shared plugin catalog. This list never supplies CLI arguments.
    let session_actions = plan
        .recommended_grants
        .get("grant-credential")
        .into_iter()
        .flatten()
        .filter_map(|spec| spec.strip_prefix("action.run/")?.split_once(':'))
        .map(|(id, _)| {
            crate::sdui::plugin_text(match id {
                "test_auth" => "Test Auth & Endpoint",
                "refresh_quota" => "Refresh Quota",
                "daily_checkin" => "Daily Check-in",
                _ => id,
            })
            .to_string()
        })
        .collect::<Vec<_>>()
        .join(" \u{b7} ");
    window.open_alert_dialog(cx, move |dialog, _, _| {
        let permission = &plan.permissions;
        // Only preselect a single, visible sign-in origin. For any other
        // combination, show the individual choices instead.
        let login = match plan
            .recommended_grants
            .get("grant-auth-origin")
            .map(Vec::as_slice)
        {
            Some([origin]) => Some(origin),
            _ => None,
        };
        let recommended = login.is_some() && use_login.get();
        let show_details = login.is_none() || expanded.get();
        let mut args = args.clone();
        let mut body = v_flex()
            .id("plugin-approval-scroll")
            .max_h(px(PLAN_REVIEW_MAX_HEIGHT))
            .overflow_y_scroll()
            .gap_2()
            .child(format!("{} · {}", plan.id, plan.version))
            .child(plan.source.clone())
            .child(tr!("plugins.host_permissions"));
        if let Some(origin) = login {
            let use_login = use_login.clone();
            let expanded = expanded.clone();
            body = body
                .child(
                    Checkbox::new("plugin-browser-session")
                        .label(if update {
                            tr!("plugins.extend_session", origin = origin)
                        } else {
                            tr!("plugins.browser_session", origin = origin)
                        })
                        .checked(recommended)
                        .on_change(move |checked, window, _| {
                            use_login.set(*checked);
                            window.refresh();
                        }),
                )
                .child(if update {
                    tr!("plugins.extend_session_hint")
                } else {
                    tr!("plugins.browser_session_hint")
                })
                .when(!session_actions.is_empty(), |body| {
                    body.child(tr!("plugins.session_actions", actions = &session_actions))
                })
                .children(
                    plan.required_upstream_origins
                        .iter()
                        .map(|origin| tr!("plugins.required_upstream", origin = origin)),
                )
                .child(
                    Button::new("plugin-permission-details")
                        .small()
                        .ghost()
                        .icon(if show_details {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .label(t!("plugins.permission_details"))
                        .on_click(move |_, window, _| {
                            expanded.set(!show_details);
                            window.refresh();
                        }),
                );
        }
        let grants = plan
            .requires
            .iter()
            .map(|cap| ("grant", cap.clone(), true))
            .chain(
                plan.optional
                    .iter()
                    .map(|cap| ("grant", cap.clone(), false)),
            )
            .chain(permission.upstream_origins.iter().map(|origin| {
                (
                    "grant-origin",
                    origin.clone(),
                    plan.required_upstream_origins.contains(origin),
                )
            }))
            .chain(
                permission
                    .auth_origins
                    .iter()
                    .map(|origin| ("grant-auth-origin", origin.clone(), false)),
            )
            .chain(permission.credentials.iter().flat_map(|(method, keys)| {
                keys.iter()
                    .map(move |key| ("grant-credential", format!("{method}:{key}"), false))
            }));
        // Only use flags and values from the declared permissions. The summary
        // and the expanded checkboxes submit the same set on confirmation.
        for (flag, value, required) in grants {
            let standalone = value == "auth.checkin@1" || value.starts_with("auth.checkin:");
            let retained = prior.as_ref().is_some_and(|prior| match flag {
                "grant" => prior.offered.contains(&value) || prior.accepted.contains(&value),
                "grant-origin" => prior.upstream_origins.contains(&value),
                "grant-auth-origin" => prior.auth_origins.contains(&value),
                "grant-credential" => value.split_once(':').is_some_and(|(method, slot)| {
                    prior
                        .credentials
                        .get(method)
                        .is_some_and(|slots| slots.iter().any(|entry| entry == slot))
                }),
                _ => false,
            });
            let grouped = recommended
                && !standalone
                && plan
                    .recommended_grants
                    .get(flag)
                    .is_some_and(|values| values.contains(&value));
            if required || grouped {
                args.push(format!("--{flag}={value}"));
            }
            if show_details || standalone {
                body = body.child(plan_checkbox(
                    flag,
                    value,
                    required || grouped || retained,
                    retained,
                    &choices,
                ));
            }
        }
        if show_details {
            body = body
                .child(serde_json::to_string_pretty(permission).unwrap_or_default())
                .child(tr!("plugins.plan_artifact"))
                .child(serde_json::to_string_pretty(&plan.artifact).unwrap_or_default());
        }
        for (title, scopes, removed) in [
            (tr!("plugins.scopes_added"), &plan.added, false),
            (tr!("plugins.scopes_retained"), &plan.retained, false),
            (tr!("plugins.scopes_removed"), &plan.removed, true),
        ] {
            if !scopes.is_empty() {
                body = body.child(title).children(
                    scopes
                        .iter()
                        .map(|scope| plan_scope(scope, removed, &choices)),
                );
            }
        }
        let selected = choices.clone();
        let page = page.clone();
        let target = target.clone();
        let label = label.clone();
        args.extend(
            plan.added
                .iter()
                .chain(&plan.retained)
                .filter(|scope| scope.required)
                .map(|scope| format!("--grant-scope={}", scope.scope_id)),
        );
        dialog
            .title(tr!("plugins.review_plan"))
            .description(body)
            .confirm()
            .ok_text(label.clone())
            .cancel_text(t!("common.cancel"))
            .on_ok(move |_, _, cx| {
                let mut args = args.clone();
                args.extend(selected.borrow().iter().cloned());
                let _ = page.update(cx, |page, cx| {
                    page.run_change(target.clone(), Change::new(label.clone(), args), cx);
                });
                true
            })
    });
}

fn plan_scope(
    scope: &NativePlanScope,
    removed: bool,
    choices: &Rc<RefCell<BTreeSet<String>>>,
) -> impl IntoElement {
    v_flex()
        .when(!removed, |body| {
            body.child(plan_checkbox(
                "grant-scope",
                scope.scope_id.clone(),
                scope.required,
                false,
                choices,
            ))
        })
        .child(serde_json::to_string_pretty(scope).unwrap_or_default())
}

fn plan_checkbox(
    flag: &str,
    value: String,
    required: bool,
    retained: bool,
    choices: &Rc<RefCell<BTreeSet<String>>>,
) -> impl IntoElement {
    let arg = format!("--{flag}={value}");
    let checked = required || choices.borrow().contains(&arg);
    let choices = choices.clone();
    let label = match flag {
        "grant-origin" if required => t!("plugins.required_upstream", origin = value).into_owned(),
        "grant-origin" => t!("plugins.optional_upstream", origin = value).into_owned(),
        "grant-auth-origin" => t!("plugins.auth_origin", origin = value).into_owned(),
        "grant" | "grant-credential" | "grant-scope" => {
            let lookup = if flag == "grant-credential" {
                value
                    .split_once(':')
                    .map_or(value.as_str(), |(method, _)| method)
            } else {
                value.as_str()
            };
            PLUGIN_GRANTS.get(lookup).map_or_else(
                || value.clone(),
                |text| {
                    let language = usize::from(rust_i18n::locale().starts_with("zh"));
                    format!("{} · {value}", text[language])
                },
            )
        }
        _ => value,
    };
    let label = if retained {
        t!("plugins.retained_grant", permission = label).into_owned()
    } else {
        label
    };
    Checkbox::new(ElementId::Name(arg.clone().into()))
        .label(label)
        .checked(checked)
        .disabled(required)
        .on_change(move |checked, window, _| {
            if *checked {
                choices.borrow_mut().insert(arg.clone());
            } else {
                choices.borrow_mut().remove(&arg);
            }
            window.refresh();
        })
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
    reviewing: bool,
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
            reviewing: false,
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

    fn card_action(
        &self,
        entry: &NativeMarketEntry,
        installed: Option<&NativePluginSummary>,
    ) -> CardAction {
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
            .is_some_and(|version| crate::updater::is_newer(entry.candidate_version(), version))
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

    fn review_plan(
        &mut self,
        source: String,
        target: Option<String>,
        update: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reviewing || is_busy(cx) {
            return;
        }
        self.reviewing = true;
        self.changes.remove(&target);
        let mut args = vec!["plugin".into(), "plan".into(), "--json".into()];
        if update {
            args.push(format!("--update={source}"));
        } else {
            args.extend(["--".into(), source.clone()]);
        }
        let work = query::<NativePluginPlan>(args, cx);
        cx.spawn_in(window, async move |view, cx| {
            let result = work.await;
            let _ = cx.update(|window, cx| {
                let _ = view.update(cx, |page, cx| {
                    page.reviewing = false;
                    match result {
                        Ok(plan) => {
                            let prior = update
                                .then(|| {
                                    page.installed()
                                        .iter()
                                        .find(|plugin| plugin.id == source)
                                        .and_then(|plugin| plugin.activation.clone())
                                })
                                .flatten();
                            show_plan(
                                plan,
                                source,
                                target,
                                update,
                                prior,
                                cx.weak_entity(),
                                window,
                                cx,
                            )
                        }
                        Err(error) => {
                            page.changes.insert(
                                target,
                                FailedChange {
                                    error: error.message.into(),
                                    retry: None,
                                },
                            );
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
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
        let approved = change
            .args
            .iter()
            .any(|arg| arg.starts_with("--approve-plan="));
        let retry = (!is_config && !approved && change.secrets.is_empty())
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

    fn render_toolbar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let installed_count = self
            .status
            .value
            .as_ref()
            .map(|status| status.plugins.len());
        let busy = is_busy(cx);
        let refreshing = self.status.loading || self.market.loading;
        let direct_busy = self.running.as_ref() == Some(&None);
        let source = self.source.read(cx).value();
        let label = if direct_busy || self.reviewing {
            tr!("plugins.working")
        } else {
            tr!("plugins.install")
        };
        let discover_active = self.tab == Tab::Discover;
        let installed_active = self.tab == Tab::Installed;
        let discover_focus = window
            .use_keyed_state("plugins-tab-discover-focus", cx, |_, cx| {
                cx.focus_handle().tab_stop(true)
            })
            .read(cx)
            .clone();
        let installed_focus = window
            .use_keyed_state("plugins-tab-installed-focus", cx, |_, cx| {
                cx.focus_handle().tab_stop(true)
            })
            .read(cx)
            .clone();
        div().w_full().px_6().child(
            v_flex()
                .mx_auto()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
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
                                .loading(refreshing)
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
                            .px_3()
                            .py_2p5()
                            .gap_2()
                            .rounded_lg()
                            .bg(colors.muted)
                            .border_1()
                            .border_color(colors.border)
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
                                            .disabled(
                                                busy || self.reviewing || source.trim().is_empty(),
                                            )
                                            .on_click(cx.listener(|page, _, window, cx| {
                                                let source =
                                                    page.source.read(cx).value().trim().to_owned();
                                                page.review_plan(source, None, false, window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("plugins-direct-install-close")
                                            .small()
                                            .ghost()
                                            .compact()
                                            .icon(IconName::X)
                                            .on_click(cx.listener(|page, _, _, cx| {
                                                page.direct_install_open = false;
                                                cx.notify();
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
                        .w_full()
                        .items_end()
                        .justify_between()
                        .gap_3()
                        .border_b_1()
                        .border_color(colors.border)
                        .child(
                            h_flex()
                                .items_center()
                                .gap_5()
                                .child({
                                    let focus = discover_focus.clone();
                                    div()
                                        .id("plugins-tab-discover")
                                        .track_focus(&discover_focus)
                                        .tab_stop(true)
                                        .relative()
                                        .pt(px(4.0))
                                        .pb(px(10.0))
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .text_size(px(13.5))
                                        .when(discover_active, |tab| {
                                            tab.font_semibold().text_color(colors.foreground)
                                        })
                                        .when(!discover_active, |tab| {
                                            tab.font_medium()
                                                .text_color(colors.muted_foreground)
                                                .hover(move |style| {
                                                    style.text_color(colors.foreground)
                                                })
                                        })
                                        .focus_visible(move |tab| {
                                            tab.shadow(vec![BoxShadow {
                                                color: colors.ring,
                                                offset: point(px(0.0), px(0.0)),
                                                blur_radius: px(0.0),
                                                spread_radius: px(2.0),
                                                inset: false,
                                            }])
                                        })
                                        .on_click(cx.listener(|page, _, _, cx| {
                                            page.set_tab(Tab::Discover, cx);
                                        }))
                                        .on_key_down(cx.listener(
                                            move |page,
                                                  event: &gpui_kit::KeyDownEvent,
                                                  window,
                                                  cx| {
                                                if focus.is_focused(window)
                                                    && matches!(
                                                        event.keystroke.key.as_str(),
                                                        "enter" | "space"
                                                    )
                                                {
                                                    page.set_tab(Tab::Discover, cx);
                                                    cx.stop_propagation();
                                                }
                                            },
                                        ))
                                        .child(tr!("plugins.discover"))
                                        .when(discover_active, |tab| {
                                            tab.child(
                                                div()
                                                    .absolute()
                                                    .left_0()
                                                    .right_0()
                                                    .bottom(px(-1.0))
                                                    .h(px(2.0))
                                                    .rounded_full()
                                                    .bg(colors.foreground),
                                            )
                                        })
                                })
                                .child({
                                    let focus = installed_focus.clone();
                                    h_flex()
                                        .id("plugins-tab-installed")
                                        .track_focus(&installed_focus)
                                        .tab_stop(true)
                                        .relative()
                                        .items_center()
                                        .gap_1p5()
                                        .pt(px(4.0))
                                        .pb(px(10.0))
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .text_size(px(13.5))
                                        .when(installed_active, |tab| {
                                            tab.font_semibold().text_color(colors.foreground)
                                        })
                                        .when(!installed_active, |tab| {
                                            tab.font_medium()
                                                .text_color(colors.muted_foreground)
                                                .hover(move |style| {
                                                    style.text_color(colors.foreground)
                                                })
                                        })
                                        .focus_visible(move |tab| {
                                            tab.shadow(vec![BoxShadow {
                                                color: colors.ring,
                                                offset: point(px(0.0), px(0.0)),
                                                blur_radius: px(0.0),
                                                spread_radius: px(2.0),
                                                inset: false,
                                            }])
                                        })
                                        .on_click(cx.listener(|page, _, _, cx| {
                                            page.set_tab(Tab::Installed, cx);
                                        }))
                                        .on_key_down(cx.listener(
                                            move |page,
                                                  event: &gpui_kit::KeyDownEvent,
                                                  window,
                                                  cx| {
                                                if focus.is_focused(window)
                                                    && matches!(
                                                        event.keystroke.key.as_str(),
                                                        "enter" | "space"
                                                    )
                                                {
                                                    page.set_tab(Tab::Installed, cx);
                                                    cx.stop_propagation();
                                                }
                                            },
                                        ))
                                        .child(tr!("plugins.installed"))
                                        .when_some(installed_count, |tab, count| {
                                            tab.child(
                                                div()
                                                    .px(px(5.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(colors.muted)
                                                    .text_size(px(11.0))
                                                    .font_medium()
                                                    .text_color(colors.muted_foreground)
                                                    .child(count.to_string()),
                                            )
                                        })
                                        .when(installed_active, |tab| {
                                            tab.child(
                                                div()
                                                    .absolute()
                                                    .left_0()
                                                    .right_0()
                                                    .bottom(px(-1.0))
                                                    .h(px(2.0))
                                                    .rounded_full()
                                                    .bg(colors.foreground),
                                            )
                                        })
                                }),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .pb(px(7.0))
                                .child(Select::new(&self.kind).small().w(px(124.0)))
                                .child(
                                    div().w(px(220.0)).child(
                                        Input::new(&self.search)
                                            .small()
                                            .prefix(Icon::new(IconName::Search).small()),
                                    ),
                                ),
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
        discover: bool,
        columns: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        if !discover {
            return div()
                .w_full()
                .px_6()
                .pt_2()
                .child(
                    v_flex()
                        .mx_auto()
                        .w_full()
                        .max_w(px(CONTENT_MAX_WIDTH))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.group_box)
                        .overflow_hidden()
                        .children((0usize..3).map(|row| {
                            h_flex()
                                .id(("plugin-row-skeleton", row))
                                .w_full()
                                .px_4()
                                .py_3()
                                .gap_3()
                                .when(row > 0, |item| {
                                    item.border_t_1().border_color(colors.border)
                                })
                                .child(Skeleton::new().size(px(34.0)).rounded(px(7.0)))
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .gap_2()
                                        .child(Skeleton::new().w_40().h_3())
                                        .child(Skeleton::new().w_72().h_3()),
                                )
                        })),
                )
                .into_any_element();
        }
        div()
            .w_full()
            .px_6()
            .pt_2()
            .child(
                v_flex()
                    .mx_auto()
                    .w_full()
                    .max_w(px(CONTENT_MAX_WIDTH))
                    .gap(px(CARD_GAP))
                    .children((0..2).map(|row| {
                        h_flex()
                            .w_full()
                            .gap(px(CARD_GAP))
                            .children((0..columns).map(move |column| {
                                v_flex()
                                    .id(("plugin-skeleton", row * columns + column))
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(CARD_HEIGHT))
                                    .px_4()
                                    .py(px(14.0))
                                    .justify_between()
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(colors.border)
                                    .bg(colors.group_box)
                                    .child(
                                        h_flex()
                                            .gap_3()
                                            .child(Skeleton::new().size(px(34.0)).rounded(px(7.0)))
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .gap_1p5()
                                                    .child(Skeleton::new().w_40().h_3())
                                                    .child(Skeleton::new().w_24().h_2p5()),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .gap_1p5()
                                            .child(Skeleton::new().w_full().h_3())
                                            .child(Skeleton::new().w_48().h_3()),
                                    )
                                    .child(Skeleton::new().w_32().h_3())
                            }))
                    })),
            )
            .into_any_element()
    }

    fn render_card(
        &self,
        entry: &NativeMarketEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        let id = entry.id.clone();
        let detail_id = id.clone();
        let action_id = id.clone();
        let installed = self.installed().iter().find(|plugin| plugin.id == id);
        let action = self.card_action(entry, installed);
        let version = installed.map_or_else(|| entry.candidate_version(), |p| p.version.as_str());
        let pending = self.running.as_ref().and_then(|id| id.as_ref()) == Some(&id);
        let focus_id = ElementId::Name(format!("plugin-card-focus-{id}").into());
        let focus = window
            .use_keyed_state(focus_id, cx, |_, cx| cx.focus_handle().tab_stop(true))
            .read(cx)
            .clone();
        let card_id = id.clone();
        let failure = self.changes.get(&Some(id.clone()));
        let keyboard_id = id.clone();
        let action_control: AnyElement = if matches!(action, CardAction::Installed) {
            installed_indicator(pending, cx).into_any_element()
        } else {
            let primary = matches!(action, CardAction::Install | CardAction::Update);
            let button = Button::new(ElementId::Name(format!("plugin-action-{detail_id}").into()))
                .small()
                .when(primary, |button| button.primary())
                .when(!primary, |button| button.outline())
                .label(if pending {
                    tr!("plugins.working")
                } else {
                    action.label()
                })
                .loading(pending)
                .disabled(is_busy(cx) || self.reviewing)
                .on_click(cx.listener(move |page, _, window, cx| {
                    cx.stop_propagation();
                    match action {
                        CardAction::Configure => page.open_detail(&action_id, window, cx),
                        CardAction::Install | CardAction::Update => page.review_plan(
                            action_id.clone(),
                            Some(action_id.clone()),
                            matches!(action, CardAction::Update),
                            window,
                            cx,
                        ),
                        CardAction::Enable => page.run_change(
                            Some(action_id.clone()),
                            plugin_change(action.label(), "enable", &action_id),
                            cx,
                        ),
                        CardAction::Installed => {}
                    }
                }));
            button.into_any_element()
        };
        v_flex()
            .id(ElementId::Name(format!("plugin-card-{id}").into()))
            .track_focus(&focus)
            .tab_stop(true)
            .flex_1()
            .min_w_0()
            .h(px(CARD_HEIGHT))
            .px_4()
            .py(px(14.0))
            .justify_between()
            .rounded(px(8.0))
            .border_1()
            .border_color(colors.border)
            .bg(colors.group_box)
            .hover(move |style| style.bg(colors.list_hover).border_color(colors.input))
            .focus_visible(move |card| {
                card.border_color(colors.primary).shadow(vec![BoxShadow {
                    color: colors.ring,
                    offset: point(px(0.0), px(0.0)),
                    blur_radius: px(0.0),
                    spread_radius: px(2.0),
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
                    .items_start()
                    .gap_3()
                    .child(plugin_icon_tile(&entry.kinds, false, cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_semibold()
                                    .text_color(colors.foreground)
                                    .truncate()
                                    .child(entry.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(colors.muted_foreground)
                                    .truncate()
                                    .child(entry.author.as_ref().map_or_else(
                                        || entry.id.clone(),
                                        |author| format!("{author} \u{b7} {}", entry.id),
                                    )),
                            ),
                    )
                    .child(div().flex_none().child(action_control)),
            )
            .child(
                div()
                    .h(px(38.0))
                    .overflow_hidden()
                    .text_size(px(12.5))
                    .line_height(px(19.0))
                    .text_color(if failure.is_some() {
                        colors.danger
                    } else {
                        colors.foreground.opacity(0.74)
                    })
                    .line_clamp(2)
                    .child(failure.map_or_else(
                        || localized_desc(&entry.description, entry.description_zh.as_deref()),
                        |failure| failure.error.clone(),
                    )),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .overflow_hidden()
                            .children(
                                entry
                                    .kinds
                                    .iter()
                                    .take(2)
                                    .map(|kind| muted_tag(kind_label(kind), cx)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(colors.muted_foreground)
                                    .truncate()
                                    .child(format!("\u{b7}  {}", runtime_label(&entry.runtime))),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.0))
                            .text_color(colors.muted_foreground.opacity(0.78))
                            .child(format!("v{version}")),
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
            .min_h(px(62.0))
            .px_4()
            .py_3()
            .gap_3()
            .hover(move |row| row.bg(colors.list_hover))
            .focus_visible(move |row| row.bg(colors.list_hover))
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
                    .opacity(if enabled { 1.0 } else { 0.45 })
                    .child(plugin_icon_tile(&plugin.kinds, false, cx)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(13.5))
                                    .font_semibold()
                                    .text_color(if enabled {
                                        colors.foreground
                                    } else {
                                        colors.muted_foreground
                                    })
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
                                    .map(|kind| muted_tag(kind_label(kind), cx)),
                            )
                            .when(!enabled, |row| {
                                row.child(muted_tag(tr!("plugins.disabled"), cx))
                            })
                            .when(missing, |row| {
                                row.child(status_label(
                                    tr!("plugins.credentials_missing"),
                                    colors.warning,
                                    colors.warning,
                                ))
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
                    .items_center()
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
                    )
                    .child(
                        Icon::new(IconName::ChevronRight)
                            .size(px(14.0))
                            .text_color(colors.muted_foreground.opacity(0.45)),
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
        if let Some(status) = self
            .status
            .value
            .as_ref()
            .filter(|status| !status.toasts.is_empty())
        {
            let plugin_names: BTreeMap<_, _> = status
                .plugins
                .iter()
                .map(|plugin| (&plugin.id, &plugin.name))
                .collect();
            let mut notifications = Vec::new();
            let seen = cx.default_global::<SeenPluginToasts>();
            for toast in &status.toasts {
                if toast.id.is_empty() || !seen.0.insert(toast.id.clone()) {
                    continue;
                }
                let name = plugin_names
                    .get(&toast.plugin_id)
                    .copied()
                    .unwrap_or(&toast.plugin_id);
                let message: String = toast.message.chars().take(1600).collect();
                let title: String = toast.title.chars().take(160).collect();
                let heading = if title.is_empty() {
                    name.clone()
                } else {
                    format!("{name} · {title}")
                };
                let notification = match toast.variant.as_str() {
                    "success" => Notification::success(message),
                    "warning" => Notification::warning(message),
                    "error" => Notification::error(message),
                    _ => Notification::info(message),
                };
                notifications.push(notification.title(heading));
            }
            if !notifications.is_empty() {
                window.defer(cx, move |window, cx| {
                    for notification in notifications {
                        window.push_notification(notification, cx);
                    }
                });
            }
        }
        let viewport_width =
            (f32::from(window.viewport_size().width) - SIDEBAR_WIDTH - 48.0).min(CONTENT_MAX_WIDTH);
        let columns = if viewport_width >= CARD_MIN_WIDTH * 2.0 + CARD_GAP {
            2
        } else {
            1
        };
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
            self.loading_placeholder(discover, columns, cx)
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
                            let cards: Vec<AnyElement> = ids
                                .iter()
                                .skip(row * columns)
                                .take(columns)
                                .filter_map(|id| {
                                    page.market_entry(id, cx)
                                        .map(|entry| page.render_card(entry, window, cx))
                                })
                                .collect();
                            let trailing = columns.saturating_sub(cards.len());
                            div().w_full().px_6().pt(px(6.0)).pb(px(8.0)).child(
                                h_flex()
                                    .mx_auto()
                                    .w_full()
                                    .max_w(px(CONTENT_MAX_WIDTH))
                                    .gap(px(CARD_GAP))
                                    .children(cards)
                                    .children((0..trailing).map(|_| div().flex_1().min_w_0())),
                            )
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .size_full()
            .into_any_element()
        } else {
            let colors = cx.theme().colors;
            div()
                .id("plugin-installed-list")
                .size_full()
                .px_6()
                .pt_2()
                .pb_4()
                .overflow_y_scroll()
                .child(
                    v_flex()
                        .mx_auto()
                        .w_full()
                        .max_w(px(CONTENT_MAX_WIDTH))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.group_box)
                        .overflow_hidden()
                        .children(ids.iter().enumerate().filter_map(|(index, id)| {
                            let plugin = self.installed().iter().find(|plugin| &plugin.id == id)?;
                            Some(
                                div()
                                    .w_full()
                                    .when(index > 0, |row| {
                                        row.border_t_1().border_color(colors.border)
                                    })
                                    .child(self.render_installed_row(plugin, window, cx)),
                            )
                        })),
                )
                .into_any_element()
        };
        v_flex()
            .size_full()
            .pt_3()
            .pb_3()
            .gap_3()
            .child(self.render_toolbar(window, cx))
            .when_some(self.market_feedback(cx), |page, error| {
                page.child(
                    div().w_full().px_6().child(
                        div()
                            .mx_auto()
                            .w_full()
                            .max_w(px(CONTENT_MAX_WIDTH))
                            .child(error),
                    ),
                )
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

fn muted_tag(label: SharedString, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors;
    div()
        .flex_none()
        .px(px(6.0))
        .py(px(1.5))
        .rounded(px(4.0))
        .bg(colors.muted)
        .text_size(px(11.0))
        .font_medium()
        .text_color(colors.muted_foreground)
        .child(label)
}

fn status_label(label: SharedString, dot: Hsla, text: Hsla) -> impl IntoElement {
    h_flex()
        .flex_none()
        .items_center()
        .gap_1p5()
        .child(div().size(px(6.0)).rounded_full().bg(dot))
        .child(div().text_xs().font_medium().text_color(text).child(label))
}

fn installed_indicator(pending: bool, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors;
    let (icon, icon_color, label) = if pending {
        (
            IconName::LoaderCircle,
            colors.muted_foreground,
            tr!("plugins.working"),
        )
    } else {
        (IconName::Check, colors.success, tr!("plugins.installed"))
    };
    h_flex()
        .flex_none()
        .items_center()
        .gap_1()
        .px(px(7.0))
        .py(px(3.0))
        .rounded(px(5.0))
        .bg(colors.muted)
        .child(Icon::new(icon).size(px(12.0)).text_color(icon_color))
        .child(
            div()
                .text_size(px(11.5))
                .font_medium()
                .text_color(colors.muted_foreground)
                .child(label),
        )
}

fn health_badge(status: &str, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors;
    let (label, dot, text) = match status {
        "healthy" => (
            tr!("plugins.health_healthy"),
            colors.success,
            colors.muted_foreground,
        ),
        "degraded" => (
            tr!("plugins.health_degraded"),
            colors.warning,
            colors.warning,
        ),
        "suspected_substitution" => (
            tr!("plugins.health_substitution"),
            colors.warning,
            colors.warning,
        ),
        "rate_limited" => (
            tr!("plugins.health_rate_limited"),
            colors.warning,
            colors.warning,
        ),
        "error" => (tr!("plugins.health_error"), colors.danger, colors.danger),
        _ => (
            status.to_owned().into(),
            colors.muted_foreground,
            colors.muted_foreground,
        ),
    };
    status_label(label, dot, text)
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
