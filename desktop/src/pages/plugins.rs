//! Manages the Pi packages and provider accounts exposed by the CLI.

use std::collections::VecDeque;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use rust_i18n::t;

use super::{is_busy, placeholder};
use crate::console::Console;
use crate::model::{
    MarketPackage, PluginAuthStatus, PluginCommand, PluginData, PluginInfo, PluginProvider,
    PluginStatus,
};
use crate::store::{Change, Snapshot, Store, plugin_data, query};
use crate::tr;
use crate::widgets::{Segmented, page_header, pill, row_divider, section, setting_row};

mod interaction;
mod native;

use interaction::is_web_url;
pub(super) use interaction::{
    PluginCommandRun, open_plugin_command_dialog, open_plugin_login_dialog, render_command_output,
};
use native::NativePluginsState;

const COMMAND_HISTORY_LIMIT: usize = 5;

pub(super) fn plugin_auth_badge(status: PluginAuthStatus, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors;
    let (label, color) = match status {
        PluginAuthStatus::Configured => (t!("plugins.signed_in"), colors.success),
        PluginAuthStatus::NotConfigured => (t!("plugins.not_signed_in"), colors.muted_foreground),
        PluginAuthStatus::PluginManaged => (t!("plugins.auth_managed"), colors.primary),
        PluginAuthStatus::Unknown => (t!("plugins.auth_unknown"), colors.muted_foreground),
    };
    pill(label, color)
}

pub struct PluginsPage {
    native: NativePluginsState,
    show_pi_compat: bool,
    status: Snapshot<PluginData>,
    market: Snapshot<Vec<MarketPackage>>,
    search: Entity<InputState>,
    registry_input: Entity<InputState>,
    auto_upgrade_in_progress: bool,
    auto_upgrade_failures: u8,
    auto_upgrade_target: Option<(String, String)>,
    market_query: String,
    show_installed: bool,
    selected_package: Option<String>,
    overview: Snapshot<PluginInfo>,
    overview_task: Option<gpui_kit::Task<()>>,
    command_history: VecDeque<Entity<PluginCommandRun>>,
    _subscriptions: Vec<Subscription>,
}

pub fn normalize_pkg_source(spec: &str) -> String {
    let trimmed = spec.trim();
    if trimmed.starts_with("npm:") {
        trimmed.to_owned()
    } else {
        format!("npm:{trimmed}")
    }
}

fn strip_npm_prefix(spec: &str) -> &str {
    spec.strip_prefix("npm:").unwrap_or(spec)
}

fn looks_like_npm_spec(input: &str) -> bool {
    let raw = strip_npm_prefix(input.trim());
    if raw.is_empty() || raw.len() > 256 || raw.chars().any(char::is_whitespace) {
        return false;
    }
    let name = raw
        .get(1..)
        .and_then(|rest| rest.find('@'))
        .map_or(raw, |idx| &raw[..idx + 1]);
    if let Some(stripped) = name.strip_prefix('@') {
        let Some((scope, pkg)) = stripped.split_once('/') else {
            return false;
        };
        valid_npm_segment(scope) && valid_npm_segment(pkg)
    } else {
        valid_npm_segment(name) && (name.contains('-') || input.trim().starts_with("npm:"))
    }
}

fn valid_npm_segment(seg: &str) -> bool {
    !seg.is_empty()
        && !seg.starts_with('.')
        && !seg.starts_with('_')
        && seg
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-._".contains(&b))
}

impl PluginsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("plugins.search_hint")));
        let registry_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("plugins.registry_hint")));
        let search_subscription = cx.subscribe(&search, |page, _, event, cx| match event {
            InputEvent::PressEnter { .. } => page.search(cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        let store_subscription = cx.observe(&Store::global(cx), |_, _, cx| cx.notify());
        let (native, native_search_subscription) = NativePluginsState::new(window, cx);
        let mut page = Self {
            native,
            show_pi_compat: false,
            status: Snapshot::default(),
            market: Snapshot::default(),
            search,
            registry_input,
            auto_upgrade_in_progress: false,
            auto_upgrade_failures: 0,
            auto_upgrade_target: None,
            market_query: String::new(),
            show_installed: false,
            selected_package: None,
            overview: Snapshot::default(),
            overview_task: None,
            command_history: VecDeque::new(),
            _subscriptions: vec![
                search_subscription,
                store_subscription,
                native_search_subscription,
            ],
        };
        page.reload_native_status(cx);
        page.load_native_market(cx);
        page.reload_status(cx);
        page.load_market(cx);
        cx.spawn(async move |page, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(15 * 60))
                    .await;
                if page.update(cx, |page, cx| page.reload_status(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        page
    }

    pub fn open_package_detail(
        &mut self,
        package: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let package = normalize_pkg_source(package);
        if self.selected_package.as_ref() == Some(&package) {
            return;
        }
        self.show_installed = true;
        self.selected_package = Some(package.clone());
        self.load_overview(cx);
        let view = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let body = view
                .update(cx, |page, cx| {
                    match (&page.status.value, page.selected_package.as_deref()) {
                        (Some(data), Some(selected)) if selected == package => {
                            page.package_detail(&package, data, cx).into_any_element()
                        }
                        _ => div()
                            .text_sm()
                            .text_color(cx.theme().colors.muted_foreground)
                            .child(page.status.error.clone().unwrap_or_else(|| {
                                if page.status.loading {
                                    tr!("plugins.loading")
                                } else {
                                    tr!("plugins.none_installed")
                                }
                            }))
                            .into_any_element(),
                    }
                })
                .ok();
            let view = view.clone();
            let selection = package.clone();
            dialog
                .title(strip_npm_prefix(&package).to_owned())
                .w(px(720.0))
                .children(body)
                .on_close(move |_, _, cx| {
                    let _ = view.update(cx, |page, cx| {
                        if page.selected_package.as_ref() == Some(&selection) {
                            page.selected_package = None;
                            page.overview_task = None;
                            cx.notify();
                        }
                    });
                })
        });
        cx.notify();
    }

    fn load_overview(&mut self, cx: &mut Context<Self>) {
        self.overview = Snapshot::default();
        self.overview_task = None;
        let Some(package) = self.selected_package.as_ref() else {
            return;
        };
        self.overview.begin();
        let task = query::<PluginInfo>(
            vec![
                "plugin".into(),
                "info".into(),
                format!("--spec={package}"),
                "--json".into(),
            ],
            cx,
        );
        self.overview_task = Some(cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |page, cx| {
                page.overview.finish(result);
                cx.notify();
            });
        }));
    }

    pub fn reload_status(&mut self, cx: &mut Context<Self>) {
        if !self.status.begin() {
            return;
        }
        let task = plugin_data(cx);
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |page, cx| {
                if page.status.finish(result) {
                    page.reload_status(cx);
                }
                let target = page.status.value.as_ref().and_then(|data| {
                    data.status
                        .latest_pi_version
                        .as_ref()
                        .map(|version| (data.status.npm_registry.clone(), version.clone()))
                });
                if target.is_some() && target != page.auto_upgrade_target {
                    page.auto_upgrade_target = target;
                    page.auto_upgrade_failures = 0;
                }
                if !page.auto_upgrade_in_progress
                    && page.auto_upgrade_failures < 3
                    && !is_busy(cx)
                    && page.status.value.as_ref().is_some_and(|data| {
                        data.status.node_available && data.status.pi_update_available
                    })
                {
                    page.auto_upgrade_in_progress = true;
                    page.apply(
                        Change::new(
                            t!("plugins.upgrade_runtime"),
                            ["plugin", "upgrade-runtime", "--if-outdated", "--json"],
                        ),
                        cx,
                    );
                }
                if let Some(selected) = page.selected_package.as_deref()
                    && let Some(data) = &page.status.value
                    && !data
                        .status
                        .installed_packages
                        .iter()
                        .any(|pkg| pkg == selected)
                {
                    page.selected_package = None;
                    page.overview_task = None;
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn load_market(&mut self, cx: &mut Context<Self>) {
        if !self.market.begin() {
            return;
        }
        let task = query::<Vec<MarketPackage>>(
            vec![
                "plugin".to_owned(),
                "search".to_owned(),
                format!("--query={}", self.market_query),
                "--json".to_owned(),
            ],
            cx,
        );
        cx.spawn(async move |view, cx| {
            let result = task.await;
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

    fn search(&mut self, cx: &mut Context<Self>) {
        self.market_query = self.search.read(cx).value().trim().to_owned();
        self.load_market(cx);
    }

    fn apply(&mut self, change: Change, cx: &mut Context<Self>) {
        if is_busy(cx) {
            return;
        }
        let automatic = change.args.iter().any(|arg| arg == "--if-outdated");
        let runtime_update = change
            .args
            .get(1)
            .is_some_and(|arg| arg == "upgrade-runtime");
        let task = Store::global(cx).update(cx, |store, cx| store.run(change, cx));
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let retry = view
                .update(cx, |page, cx| {
                    if automatic && result.is_err() {
                        page.auto_upgrade_failures = page.auto_upgrade_failures.saturating_add(1);
                    } else if runtime_update && result.is_ok() {
                        page.auto_upgrade_failures = 0;
                    }
                    cx.notify();
                    automatic && result.is_err() && page.auto_upgrade_failures < 3
                })
                .unwrap_or(false);
            if retry {
                cx.background_executor()
                    .timer(Duration::from_secs(60))
                    .await;
            }
            let _ = view.update(cx, |page, cx| {
                if automatic {
                    page.auto_upgrade_in_progress = false;
                }
                page.load_market(cx);
                page.reload_status(cx);
                page.load_overview(cx);
            });
        })
        .detach();
    }

    fn install_disabled(&self, cx: &App) -> bool {
        is_busy(cx)
            || !self
                .status
                .value
                .as_ref()
                .is_some_and(|data| data.status.node_available)
    }

    fn install(&mut self, spec: &str, cx: &mut Context<Self>) {
        if !spec.is_empty() && !self.install_disabled(cx) {
            self.apply(
                Change::new(
                    t!("plugins.install"),
                    ["plugin", "install", &format!("--spec={spec}"), "--json"],
                ),
                cx,
            );
        }
    }

    fn open_command(&self, command: &PluginCommand, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.weak_entity();
        open_plugin_command_dialog(
            command,
            None,
            move |output, finished, cx| {
                let _ = view.update(cx, |page, cx| {
                    if let Some(output) = output
                        && page
                            .command_history
                            .front()
                            .is_none_or(|current| current.entity_id() != output.entity_id())
                    {
                        page.command_history.push_front(output);
                        page.command_history.truncate(COMMAND_HISTORY_LIMIT);
                    }
                    if finished {
                        page.reload_status(cx);
                    }
                    cx.notify();
                });
            },
            window,
            cx,
        );
    }

    fn runtime(&self, status: &PluginStatus, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let can_update =
            status.node_available && !status.installed_packages.is_empty() && !is_busy(cx);
        let pi_status = status.pi_version.as_deref().map_or_else(
            || {
                if status.runtime_initialized {
                    tr!("plugins.runtime_unknown")
                } else {
                    tr!("plugins.runtime_pending")
                }
            },
            |version| tr!("plugins.pi_version", version = version),
        );
        let node_status = status.node_version.as_deref().map_or_else(
            || tr!("plugins.node_missing"),
            |version| tr!("plugins.node_version", version = version),
        );
        let models = if status.bridge_error.is_some() {
            tr!("plugins.models_unavailable")
        } else {
            tr!(
                "plugins.model_summary",
                providers = status.discovered_providers.len(),
                models = status.discovered_models.len()
            )
        };
        let body = v_flex()
            .child(setting_row(
                t!("plugins.runtime"),
                None,
                h_flex()
                    .gap_2()
                    .child(pill(
                        pi_status,
                        if status.runtime_initialized {
                            colors.success
                        } else {
                            colors.muted_foreground
                        },
                    ))
                    .child(pill(
                        node_status,
                        if status.node_available {
                            colors.muted_foreground
                        } else {
                            colors.warning
                        },
                    ))
                    .child(
                        Button::new("plugin-upgrade-runtime")
                            .secondary()
                            .small()
                            .label(t!("plugins.upgrade_runtime"))
                            .disabled(!status.node_available || is_busy(cx))
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.apply(
                                    Change::new(
                                        t!("plugins.upgrade_runtime"),
                                        ["plugin", "upgrade-runtime", "--json"],
                                    ),
                                    cx,
                                );
                            })),
                    ),
                cx,
            ))
            .when_some(status.latest_pi_version.as_ref(), |body, version| {
                body.child(
                    div()
                        .px_4()
                        .pb_2()
                        .text_sm()
                        .text_color(colors.muted_foreground)
                        .child(t!("plugins.latest_pi_version", version = version)),
                )
            })
            .child(row_divider(cx))
            .child(setting_row(
                t!("plugins.npm_registry"),
                None,
                pill(
                    status
                        .npm_registry
                        .trim_start_matches("https://")
                        .to_owned(),
                    colors.muted_foreground,
                ),
                cx,
            ))
            .child(
                div().px_4().pb_3().child(
                    v_flex()
                        .gap_2()
                        .child(h_flex().gap_2().children(
                            status.npm_registry_choices.iter().enumerate().map(
                                |(index, registry)| {
                                    let registry = registry.clone();
                                    let selected = registry == status.npm_registry;
                                    Button::new(("npm-registry", index))
                                        .secondary()
                                        .small()
                                        .label(registry.trim_start_matches("https://").to_owned())
                                        .disabled(selected || is_busy(cx))
                                        .on_click(cx.listener(move |page, _, _, cx| {
                                            page.apply(
                                                Change::new(
                                                    t!("plugins.npm_registry"),
                                                    [
                                                        "plugin".to_owned(),
                                                        "registry".to_owned(),
                                                        registry.clone(),
                                                        "--json".to_owned(),
                                                    ],
                                                ),
                                                cx,
                                            );
                                        }))
                                },
                            ),
                        ))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div().w_72().child(
                                        Input::new(&self.registry_input)
                                            .small()
                                            .disabled(is_busy(cx)),
                                    ),
                                )
                                .child(
                                    Button::new("save-npm-registry")
                                        .secondary()
                                        .small()
                                        .label(t!("plugins.registry_save"))
                                        .disabled(is_busy(cx))
                                        .on_click(cx.listener(|page, _, _, cx| {
                                            let value = page
                                                .registry_input
                                                .read(cx)
                                                .value()
                                                .trim()
                                                .to_owned();
                                            if !value.is_empty() {
                                                page.apply(
                                                    Change::new(
                                                        t!("plugins.npm_registry"),
                                                        [
                                                            "plugin".to_owned(),
                                                            "registry".to_owned(),
                                                            value,
                                                            "--json".to_owned(),
                                                        ],
                                                    ),
                                                    cx,
                                                );
                                            }
                                        })),
                                ),
                        ),
                ),
            )
            .child(row_divider(cx))
            .child(setting_row(
                models,
                None,
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("plugin-update-all")
                            .ghost()
                            .small()
                            .label(t!("plugins.update_all"))
                            .disabled(!can_update)
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.apply(
                                    Change::new(
                                        t!("plugins.update_all"),
                                        ["plugin", "update", "--json"],
                                    ),
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("plugin-sync")
                            .secondary()
                            .small()
                            .label(t!("plugins.sync"))
                            .disabled(!can_update)
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.apply(
                                    Change::new(t!("plugins.sync"), ["plugin", "sync", "--json"]),
                                    cx,
                                );
                            })),
                    ),
                cx,
            ));
        v_flex()
            .gap_2()
            .child(section(t!("plugins.runtime_section"), None, body, cx))
            .when(self.auto_upgrade_failures >= 3, |body| {
                body.child(
                    div()
                        .text_sm()
                        .text_color(colors.warning)
                        .child(t!("plugins.auto_upgrade_stopped")),
                )
            })
            .when_some(status.pi_update_error.clone(), |body, error| {
                body.child(
                    div()
                        .text_sm()
                        .text_color(colors.warning)
                        .child(t!("plugins.update_check_failed", error = error)),
                )
            })
            .when_some(status.bridge_error.clone(), |body, error| {
                body.child(div().text_sm().text_color(colors.danger).child(error))
            })
            .when(status.extension_errors != 0, |body| {
                body.child(div().text_sm().text_color(colors.warning).child(t!(
                    "plugins.extension_errors",
                    count = status.extension_errors
                )))
            })
    }

    fn installed(&self, data: &PluginData, cx: &mut Context<Self>) -> impl IntoElement {
        let status = &data.status;
        let busy = is_busy(cx) || !status.node_available;
        let colors = cx.theme().colors;
        let rows = status
            .installed_packages
            .iter()
            .enumerate()
            .map(|(index, spec)| {
                let update = format!("--spec={spec}");
                let remove = update.clone();
                let open_spec = spec.clone();
                let provider_count = status
                    .provider_details
                    .iter()
                    .filter(|p| p.package.as_deref() == Some(spec.as_str()))
                    .count();
                let model_count: usize = status
                    .provider_details
                    .iter()
                    .filter(|p| p.package.as_deref() == Some(spec.as_str()))
                    .map(|p| p.model_count)
                    .sum();
                let command_count = data
                    .commands
                    .iter()
                    .filter(|c| c.package.as_deref() == Some(spec.as_str()))
                    .count();
                let summary = tr!(
                    "plugins.package_summary",
                    providers = provider_count,
                    models = model_count,
                    commands = command_count
                );
                v_flex()
                    .when(index != 0, |row| row.child(row_divider(cx)))
                    .child(setting_row(
                        strip_npm_prefix(spec).to_owned(),
                        Some(summary),
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new(("plugin-manage", index))
                                    .secondary()
                                    .small()
                                    .label(t!("plugins.manage"))
                                    .on_click(cx.listener(move |page, _, window, cx| {
                                        page.open_package_detail(&open_spec, window, cx);
                                    })),
                            )
                            .child(
                                Button::new(("plugin-update", index))
                                    .ghost()
                                    .small()
                                    .label(t!("plugins.update"))
                                    .disabled(busy)
                                    .on_click(cx.listener(move |page, _, _, cx| {
                                        page.apply(
                                            Change::new(
                                                t!("plugins.update"),
                                                ["plugin", "update", &update, "--json"],
                                            ),
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new(("plugin-remove", index))
                                    .ghost()
                                    .small()
                                    .label(t!("plugins.remove"))
                                    .disabled(busy)
                                    .on_click(cx.listener(move |page, _, _, cx| {
                                        page.apply(
                                            Change::new(
                                                t!("plugins.remove"),
                                                ["plugin", "remove", &remove, "--json"],
                                            ),
                                            cx,
                                        );
                                    })),
                            ),
                        cx,
                    ))
            });
        let body = v_flex()
            .children(rows)
            .when(status.installed_packages.is_empty(), |body| {
                body.child(
                    div()
                        .px_4()
                        .py_3()
                        .text_sm()
                        .text_color(colors.muted_foreground)
                        .child(t!("plugins.none_installed")),
                )
            });
        section(t!("plugins.installed_section"), None, body, cx)
    }

    fn render_provider_rows(
        &self,
        title: SharedString,
        providers: &[PluginProvider],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy = is_busy(cx);
        let colors = cx.theme().colors;
        let rows = providers.iter().enumerate().map(|(index, provider)| {
            let argument = format!("--provider={}", provider.id);
            let provider_id = provider.id.clone();
            let mixin_id = provider.mixin_provider_id.clone();
            let auth_status = provider.auth_status;
            let detail: SharedString = format!(
                "{} · {}",
                provider.id,
                t!("plugins.model_count", count = provider.model_count)
            )
            .into();
            v_flex()
                .when(index != 0, |row| row.child(row_divider(cx)))
                .child(setting_row(
                    provider.display_name.clone(),
                    Some(detail),
                    h_flex()
                        .gap_2()
                        .child(plugin_auth_badge(auth_status, cx))
                        .when(!mixin_id.is_empty(), |actions| {
                            actions.child(
                                Button::new(("plugin-open-provider", index))
                                    .secondary()
                                    .small()
                                    .label(t!("plugins.open_provider"))
                                    .on_click(cx.listener(move |page, _, window, cx| {
                                        if page.selected_package.take().is_some() {
                                            page.overview_task = None;
                                            window.close_dialog(cx);
                                            cx.notify();
                                        }
                                        let provider = mixin_id.clone();
                                        cx.defer(move |cx| Console::open_provider(provider, cx));
                                    })),
                            )
                        })
                        .when(auth_status != PluginAuthStatus::Configured, |actions| {
                            actions.child(
                                Button::new(("plugin-login", index))
                                    .secondary()
                                    .small()
                                    .label(t!("plugins.login"))
                                    .disabled(busy)
                                    .on_click(cx.listener(move |_, _, window, cx| {
                                        let view = cx.weak_entity();
                                        open_plugin_login_dialog(
                                            provider_id.clone(),
                                            move |cx| {
                                                let _ = view
                                                    .update(cx, |page, cx| page.reload_status(cx));
                                            },
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .when(auth_status == PluginAuthStatus::Configured, |actions| {
                            actions.child(
                                Button::new(("plugin-logout", index))
                                    .ghost()
                                    .small()
                                    .label(t!("plugins.logout"))
                                    .disabled(busy)
                                    .on_click(cx.listener(move |page, _, _, cx| {
                                        page.apply(
                                            Change::new(
                                                t!("plugins.logout"),
                                                ["plugin", "auth", "logout", &argument, "--json"],
                                            ),
                                            cx,
                                        );
                                    })),
                            )
                        }),
                    cx,
                ))
        });
        let body = v_flex().children(rows).when(providers.is_empty(), |body| {
            body.child(
                div()
                    .px_4()
                    .py_3()
                    .text_sm()
                    .text_color(colors.muted_foreground)
                    .child(t!("plugins.no_providers")),
            )
        });
        section(title, None, body, cx)
    }

    fn render_command_rows(
        &self,
        title: SharedString,
        commands: &[PluginCommand],
        commands_error: Option<&str>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors;
        let busy = is_busy(cx);
        let rows = commands.iter().enumerate().map(|(index, command)| {
            let command_for_click = command.clone();
            let arg_summary = if command.arguments.is_empty() {
                None
            } else {
                let list = command
                    .arguments
                    .iter()
                    .take(8)
                    .map(|a| a.value.as_str())
                    .collect::<Vec<_>>()
                    .join(" · ");
                Some(list)
            };
            let desc_text = match (command.description.is_empty(), arg_summary) {
                (false, Some(args)) => Some(format!("{} — {}", command.description, args).into()),
                (false, None) => Some(command.description.clone().into()),
                (true, Some(args)) => Some(args.into()),
                (true, None) => None,
            };
            v_flex()
                .when(index != 0, |row| row.child(row_divider(cx)))
                .child(setting_row(
                    format!("/{}", command.name),
                    desc_text,
                    Button::new(("plugin-command", index))
                        .secondary()
                        .small()
                        .label(t!("plugins.run"))
                        .disabled(busy)
                        .on_click(cx.listener(move |page, _, window, cx| {
                            page.open_command(&command_for_click, window, cx);
                        })),
                    cx,
                ))
        });
        let body = v_flex()
            .children(rows)
            .when(commands.is_empty() && commands_error.is_none(), |body| {
                body.child(
                    div()
                        .px_4()
                        .py_3()
                        .text_sm()
                        .text_color(colors.muted_foreground)
                        .child(t!("plugins.no_commands")),
                )
            })
            .when_some(commands_error, |body, error| {
                body.child(
                    div()
                        .px_4()
                        .py_3()
                        .text_sm()
                        .text_color(colors.danger)
                        .child(error.to_owned()),
                )
            })
            .children(
                self.command_history
                    .iter()
                    .map(|run| run.read(cx))
                    .filter(|run| commands.iter().any(|command| command.name == run.name))
                    .map(|run| {
                        v_flex()
                            .child(row_divider(cx))
                            .child(render_command_output(run, cx))
                    }),
            );
        section(title, None, body, cx)
    }

    fn render_overview(&self, package: &str, cx: &App) -> impl IntoElement {
        let colors = cx.theme().colors;
        let body = v_flex()
            .gap_2()
            .when(self.overview.loading, |body| {
                body.child(
                    div()
                        .text_sm()
                        .text_color(colors.muted_foreground)
                        .child(t!("plugins.loading")),
                )
            })
            .when_some(self.overview.error.clone(), |body, error| {
                body.child(div().text_sm().text_color(colors.danger).child(error))
            })
            .when_some(self.overview.value.as_ref(), |body, info| {
                body.when_some(info.description.clone(), |body, description| {
                    body.child(div().text_sm().child(description))
                })
                .when_some(info.version.as_deref(), |body, version| {
                    body.child(
                        div()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .child(t!("plugins.overview_version", version = version)),
                    )
                })
                .when_some(info.homepage.clone(), |body, url| {
                    body.child(
                        Button::new("plugin-homepage")
                            .link()
                            .small()
                            .label(url.clone())
                            .disabled(!is_web_url(&url))
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    )
                })
                .when_some(info.readme.clone(), |body, readme| {
                    body.child(
                        TextView::markdown(format!("plugin-readme-{package}"), readme)
                            .on_link_click(|url, _, _, cx| {
                                if is_web_url(url) {
                                    cx.open_url(url);
                                }
                            }),
                    )
                })
            });
        section(
            t!("plugins.overview"),
            None,
            div().px_4().py_3().child(body),
            cx,
        )
    }

    fn package_detail(
        &self,
        package: &str,
        data: &PluginData,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy = is_busy(cx) || !data.status.node_available;
        let update_arg = format!("--spec={package}");
        let remove_arg = update_arg.clone();
        let pkg_providers: Vec<PluginProvider> = data
            .status
            .provider_details
            .iter()
            .filter(|p| p.package.as_deref() == Some(package))
            .cloned()
            .collect();
        let pkg_commands: Vec<PluginCommand> = data
            .commands
            .iter()
            .filter(|c| c.package.as_deref() == Some(package))
            .cloned()
            .collect();
        let actions = h_flex()
            .justify_end()
            .gap_2()
            .child(
                Button::new("plugin-detail-sync")
                    .secondary()
                    .small()
                    .label(t!("plugins.sync"))
                    .disabled(busy)
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.apply(
                            Change::new(t!("plugins.sync"), ["plugin", "sync", "--json"]),
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("plugin-detail-update")
                    .ghost()
                    .small()
                    .label(t!("plugins.update"))
                    .disabled(busy)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.apply(
                            Change::new(
                                t!("plugins.update"),
                                ["plugin", "update", &update_arg, "--json"],
                            ),
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("plugin-detail-remove")
                    .ghost()
                    .small()
                    .label(t!("plugins.remove"))
                    .disabled(busy)
                    .on_click(cx.listener(move |page, _, window, cx| {
                        if is_busy(cx) {
                            return;
                        }
                        page.selected_package = None;
                        page.overview_task = None;
                        window.close_dialog(cx);
                        page.apply(
                            Change::new(
                                t!("plugins.remove"),
                                ["plugin", "remove", &remove_arg, "--json"],
                            ),
                            cx,
                        );
                    })),
            );
        v_flex()
            .flex_none()
            .gap_4()
            .child(actions)
            .child(self.render_overview(package, cx))
            .child(self.render_provider_rows(
                t!("plugins.provider_section").into(),
                &pkg_providers,
                cx,
            ))
            .child(self.render_command_rows(
                t!("plugins.command_section").into(),
                &pkg_commands,
                data.commands_error.as_deref(),
                cx,
            ))
    }

    fn marketplace(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let install_disabled = self.install_disabled(cx);
        let typed = self.search.read(cx).value().trim().to_owned();
        let already_installed = self.status.value.as_ref().is_some_and(|data| {
            let normalized = normalize_pkg_source(&typed);
            data.status
                .installed_packages
                .iter()
                .any(|pkg| pkg == &normalized || strip_npm_prefix(pkg) == strip_npm_prefix(&typed))
        });
        let direct_spec = (looks_like_npm_spec(&typed) && !already_installed).then_some(typed);
        let toolbar = v_flex()
            .gap_2()
            .px_4()
            .py_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div().min_w_0().flex_1().child(
                            Input::new(&self.search)
                                .small()
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).small()),
                        ),
                    )
                    .child(
                        Button::new("plugin-search")
                            .secondary()
                            .small()
                            .label(t!("plugins.search"))
                            .disabled(self.market.loading)
                            .loading(self.market.loading)
                            .on_click(cx.listener(|page, _, _, cx| page.search(cx))),
                    ),
            )
            .when_some(direct_spec, |bar, spec| {
                let label = tr!("plugins.direct_install", spec = strip_npm_prefix(&spec));
                bar.child(
                    h_flex().justify_end().child(
                        Button::new("plugin-direct-install")
                            .primary()
                            .small()
                            .label(label)
                            .disabled(install_disabled)
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.install(&spec, cx);
                            })),
                    ),
                )
            });
        let packages = self.market.value.as_deref().unwrap_or_default();
        let rows = packages.iter().enumerate().map(|(index, package)| {
            let name = package.name.clone();
            v_flex().child(row_divider(cx)).child(
                h_flex()
                    .gap_3()
                    .px_4()
                    .py_2()
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_medium()
                                            .text_sm()
                                            .child(name.clone()),
                                    )
                                    .when_some(package.version.as_ref(), |row, version| {
                                        row.child(pill(version.clone(), colors.muted_foreground))
                                    }),
                            )
                            .when(!package.description.is_empty(), |row| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .line_clamp(2)
                                        .text_color(colors.muted_foreground)
                                        .child(package.description.clone()),
                                )
                            }),
                    )
                    .child(
                        Button::new(("plugin-market-install", index))
                            .ghost()
                            .small()
                            .label(if package.installed {
                                t!("plugins.already_installed")
                            } else {
                                t!("plugins.install")
                            })
                            .disabled(install_disabled || self.market.loading || package.installed)
                            .on_click(cx.listener(move |page, _, _, cx| page.install(&name, cx))),
                    ),
            )
        });
        let body = v_flex()
            .child(toolbar)
            .when_some(self.market.error.clone(), |body, error| {
                body.child(
                    div()
                        .px_4()
                        .pb_3()
                        .text_sm()
                        .text_color(colors.danger)
                        .child(error),
                )
            })
            .when(
                !self.market.loading && self.market.error.is_none() && packages.is_empty(),
                |body| {
                    body.child(
                        div()
                            .px_4()
                            .pb_3()
                            .text_sm()
                            .text_color(colors.muted_foreground)
                            .child(t!("plugins.no_results")),
                    )
                },
            )
            .children(rows);
        section(t!("plugins.market_section"), None, body, cx)
    }
}

impl Render for PluginsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let refresh = Button::new("plugin-refresh")
            .ghost()
            .small()
            .icon(IconName::RefreshCw)
            .label(t!("plugins.refresh"))
            .disabled(self.status.loading || self.native.status.loading)
            .loading(self.status.loading || self.native.status.loading)
            .on_click(cx.listener(|page, _, _, cx| {
                page.auto_upgrade_failures = 0;
                page.reload_native_status(cx);
                page.load_native_market(cx);
                page.reload_status(cx);
                page.load_market(cx);
                page.load_overview(cx);
            }));
        let colors = cx.theme().colors;
        let busy = Store::global(cx).read(cx).busy();
        let mode_tabs = Segmented::new("plugin-mode-tabs")
            .items([t!("plugins.native_tab"), t!("plugins.pi_compat_tab")])
            .selected(usize::from(self.show_pi_compat))
            .on_change(cx.listener(|page, selected, _, cx| {
                page.show_pi_compat = *selected == 1;
                cx.notify();
            }));
        let body =
            v_flex()
                .mx_auto()
                .w_full()
                .max_w(gpui_kit::rems(56.0))
                .px_6()
                .pt_3()
                .pb_6()
                .gap_4()
                .child(page_header(
                    IconName::Puzzle,
                    t!("console.page.plugins"),
                    None,
                    refresh,
                    cx,
                ))
                .child(h_flex().child(mode_tabs))
                .when_some(busy, |body, (label, detail)| {
                    body.child(div().text_sm().text_color(colors.muted_foreground).child(
                        detail.unwrap_or_else(|| tr!("plugins.in_progress", action = label)),
                    ))
                });
        if !self.show_pi_compat {
            let native_content = self.render_native_tab(cx);
            return div()
                .id("plugins-scroll")
                .size_full()
                .overflow_y_scroll()
                .child(body.child(native_content))
                .into_any_element();
        }
        let Some(data) = &self.status.value else {
            let retry = Button::new("plugin-status-retry")
                .label(t!("plugins.refresh"))
                .on_click(cx.listener(|page, _, _, cx| page.reload_status(cx)));
            return v_flex()
                .size_full()
                .child(body)
                .child(div().flex_1().child(placeholder(
                    IconName::Puzzle,
                    if self.status.error.is_some() {
                        tr!("plugins.load_failed")
                    } else {
                        tr!("plugins.loading")
                    },
                    self.status.error.clone(),
                    self.status.error.as_ref().map(|_| retry),
                    cx,
                )))
                .into_any_element();
        };
        let tabs = Segmented::new("plugin-sections")
            .items([t!("plugins.market_tab"), t!("plugins.installed_tab")])
            .selected(usize::from(self.show_installed))
            .on_change(cx.listener(|page, selected, _, cx| {
                page.show_installed = *selected == 1;
                cx.notify();
            }));
        let content = if self.show_installed {
            let orphan_providers: Vec<PluginProvider> = data
                .status
                .provider_details
                .iter()
                .filter(|p| p.package.is_none())
                .cloned()
                .collect();
            let orphan_commands: Vec<PluginCommand> = data
                .commands
                .iter()
                .filter(|c| c.package.is_none())
                .cloned()
                .collect();
            v_flex()
                .gap_4()
                .child(self.installed(data, cx))
                .when(!orphan_providers.is_empty(), |body| {
                    body.child(self.render_provider_rows(
                        t!("plugins.unattributed_providers").into(),
                        &orphan_providers,
                        cx,
                    ))
                })
                .when(!orphan_commands.is_empty(), |body| {
                    body.child(self.render_command_rows(
                        t!("plugins.unattributed_commands").into(),
                        &orphan_commands,
                        data.commands_error.as_deref(),
                        cx,
                    ))
                })
                .into_any_element()
        } else {
            self.marketplace(cx).into_any_element()
        };
        div()
            .id("plugins-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(
                body.when_some(self.status.error.clone(), |body, error| {
                    body.child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().colors.danger)
                            .child(error),
                    )
                })
                .child(self.runtime(&data.status, cx))
                .child(h_flex().child(tabs))
                .child(content),
            )
            .into_any_element()
    }
}
