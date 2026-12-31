//! Providers page: the provider list on the left and the selected
//! provider's models or connection settings on the right.

use std::collections::HashMap;

use gpui_kit::App;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AppContext as _, Context, ElementId, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, prelude::FluentBuilder as _, px, svg,
};
use rust_i18n::t;

use super::connection::{ConnectionView, confirm_remove_provider, open_add_provider};
use super::is_busy;
use super::models::ModelsView;
use super::placeholder;
use crate::console::Console;
use crate::model::Provider;
use crate::provider_order::{self, List};
use crate::store::Store;
use crate::tr;
use crate::widgets::{Segmented, pill, provider_logo, provider_logo_for, status_dot};

const MODELS_TAB: usize = 0;
const CONNECTION_TAB: usize = 1;

pub struct ProvidersPage {
    store: Entity<Store>,
    selected: Option<String>,
    editing_order: bool,
    tab: usize,
    models: HashMap<String, Entity<ModelsView>>,
    connections: HashMap<String, Entity<ConnectionView>>,
    _subscriptions: Vec<Subscription>,
}

impl ProvidersPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = Store::global(cx);
        let subscription =
            cx.observe_in(&store, window, |page, _, window, cx| page.sync(window, cx));
        let mut page = Self {
            store,
            selected: None,
            editing_order: false,
            tab: MODELS_TAB,
            models: HashMap::new(),
            connections: HashMap::new(),
            _subscriptions: vec![subscription],
        };
        page.sync(window, cx);
        page
    }

    pub fn focus_provider(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.select(id, window, cx);
    }

    fn providers<'a>(&self, cx: &'a gpui_kit::App) -> &'a [Provider] {
        self.store
            .read(cx)
            .providers
            .value
            .as_ref()
            .map_or(&[], |list| list.providers.as_slice())
    }

    /// Keeps the selection valid and hands fresh snapshots to retained views.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let providers = self.providers(cx);
        let still_listed = self
            .selected
            .as_ref()
            .is_some_and(|id| providers.iter().any(|provider| &provider.id == id));
        if !still_listed {
            self.selected = List::Sidebar
                .rows(self.store.read(cx))
                .next()
                .map(|p| p.id.clone());
        }
        self.models
            .retain(|id, _| providers.iter().any(|provider| &provider.id == id));
        self.connections
            .retain(|id, _| providers.iter().any(|provider| &provider.id == id));
        // Only retained views need an owned snapshot across the mutable GPUI update.
        let retained: Vec<_> = providers
            .iter()
            .filter(|provider| {
                self.models.contains_key(&provider.id)
                    || self.connections.contains_key(&provider.id)
            })
            .cloned()
            .collect();
        for provider in retained {
            if let Some(view) = self.models.get(&provider.id) {
                if !self.connections.contains_key(&provider.id) {
                    view.update(cx, |view, cx| view.sync(provider, window, cx));
                    continue;
                }
                view.update(cx, |view, cx| view.sync(provider.clone(), window, cx));
            }
            if let Some(view) = self.connections.get(&provider.id) {
                view.update(cx, |view, cx| view.sync(provider, cx));
            }
        }
        self.ensure_views(window, cx);
        cx.notify();
    }

    fn ensure_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.selected_provider(cx) else {
            return;
        };
        if self.tab == MODELS_TAB && !self.models.contains_key(&provider.id) {
            let provider = provider.clone();
            let id = provider.id.clone();
            let view = cx.new(|cx| ModelsView::new(provider, window, cx));
            self.models.insert(id, view);
        } else if self.tab == CONNECTION_TAB && !self.connections.contains_key(&provider.id) {
            let provider = provider.clone();
            let id = provider.id.clone();
            let view = cx.new(|cx| ConnectionView::new(Some(provider), window, cx));
            self.connections.insert(id, view);
        }
    }

    fn selected_provider<'a>(&self, cx: &'a gpui_kit::App) -> Option<&'a Provider> {
        let selected = self.selected.as_ref()?;
        self.providers(cx)
            .iter()
            .find(|provider| &provider.id == selected)
    }

    fn select(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(id);
        self.ensure_views(window, cx);
        self.prune_views(cx);
        cx.notify();
    }

    /// Drops views for providers that are neither selected nor holding a
    /// draft, so browsing providers does not keep one entity per click.
    fn prune_views(&mut self, cx: &App) {
        let selected = self.selected.clone();
        self.models
            .retain(|id, view| selected.as_ref() == Some(id) || view.read(cx).is_dirty());
        self.connections
            .retain(|id, view| selected.as_ref() == Some(id) || view.read(cx).is_dirty());
    }

    fn render_sidebar(&self, cx: &Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        // The backend advertises which rows can be removed; the default ChatGPT
        // account is an ordinary instance now, so it is no longer always built in.
        let removable = self
            .selected_provider(cx)
            .filter(|provider| provider.supports_action("remove"))
            .map(|provider| (provider.id.clone(), provider.display_name.clone()));
        let can_remove = removable.is_some() && !is_busy(cx);
        let store = self.store.read(cx);
        let providers = List::Sidebar.rows(store);
        let count = self.providers(cx).len();
        let rows = providers.map(|provider| {
            let selected = self.selected.as_ref() == Some(&provider.id);
            let id = provider.id.clone();
            let (dot, state) = readiness(provider, cx);
            let enabled = provider.enabled;
            h_flex()
                .id(ElementId::Name(format!("provider-{}", provider.id).into()))
                .gap_2p5()
                .px_2()
                .py_2()
                .flex_none()
                .rounded(cx.theme().radius)
                .cursor_pointer()
                .when(count > 1, |row| {
                    provider_order::draggable(row, provider, List::Sidebar)
                })
                .when(selected, |row| row.bg(colors.list_active))
                .when(!selected, |row| {
                    row.hover(|style| style.bg(colors.list_hover))
                })
                .on_click(
                    cx.listener(move |page, _, window, cx| page.select(id.clone(), window, cx)),
                )
                .child(
                    div()
                        .when(!enabled, |logo| logo.opacity(0.5))
                        .child(provider_logo_for(provider, false, cx)),
                )
                .child(
                    v_flex()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            div()
                                .text_sm()
                                .when(selected, |name| name.font_semibold())
                                .when(!selected, |name| name.font_medium())
                                .truncate()
                                .when(!enabled, |name| name.text_color(colors.muted_foreground))
                                .child(provider.display_name.clone()),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(status_dot(dot))
                                .child(div().truncate().child(t!(
                                    "providers.row_detail",
                                    state = state,
                                    selected = provider.selected_models.len(),
                                    total = provider.cached_models.len()
                                ))),
                        ),
                )
        });
        v_flex()
            .w_64()
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(colors.border)
            .child(
                h_flex()
                    .pl_4()
                    .pr_2()
                    .pt_2()
                    .pb_3()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(t!("console.page.providers")),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .when(
                                !self.editing_order
                                    && (count > 1 || !store.sidebar_order.ids.is_empty()),
                                |bar| {
                                    bar.child(
                                        Button::new("sort-providers")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::ArrowUpDown)
                                            .label(tr!("panel.order"))
                                            .tooltip(tr!("panel.order_hint"))
                                            .on_click(cx.listener(|page, _, _, cx| {
                                                page.editing_order = true;
                                                cx.notify();
                                            })),
                                    )
                                },
                            )
                            .child(
                                Button::new("add-provider")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Plus)
                                    .tooltip(tr!("providers.add"))
                                    .on_click(|_, window, cx| open_add_provider(None, window, cx)),
                            )
                            .child(div().w_px().h_4().bg(colors.border))
                            .child(
                                Button::new("remove-selected-provider")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Minus)
                                    .tooltip(tr!("connection.remove"))
                                    .disabled(!can_remove)
                                    .on_click(move |_, window, cx| {
                                        if let Some((id, name)) = &removable {
                                            confirm_remove_provider(id, name, window, cx);
                                        }
                                    }),
                            ),
                    ),
            )
            .when(store.sidebar_save_failed, |bar| {
                bar.child(
                    h_flex()
                        .gap_1()
                        .justify_between()
                        .px_2()
                        .text_xs()
                        .text_color(colors.danger)
                        .child(div().flex_1().child(t!("providers.order_failed")))
                        .child(provider_order::retry_save(
                            crate::preferences::Preference::SidebarOrder,
                            "retry-sidebarorder",
                        )),
                )
            })
            .when(!self.editing_order, |bar| {
                bar.child(
                    div().px_2().pb_2().child(
                        Button::new("open-gateway-catalog")
                            .w_full()
                            .ghost()
                            .small()
                            .icon(IconName::Search)
                            .label(t!("catalog.title"))
                            .on_click(|_, window, cx| super::catalog::open(window, cx)),
                    ),
                )
            })
            .child(
                v_flex()
                    .id(if self.editing_order {
                        "provider-editor"
                    } else {
                        "provider-list"
                    })
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_2()
                    .gap_1()
                    .when(!self.editing_order, |list| list.children(rows))
                    .when(self.editing_order, |list| {
                        let done = Button::new("sidebar-done")
                            .secondary()
                            .xsmall()
                            .label(tr!("panel.order_done"))
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.editing_order = false;
                                cx.notify();
                            }));
                        list.child(provider_order::editor(List::Sidebar, done, cx))
                    }),
            )
    }

    fn render_header(&self, provider: &Provider, cx: &Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let (state_color, state) = readiness(provider, cx);
        let show_status = !provider.is_healthy();
        let show_subtitle = self.tab == 1;
        h_flex()
            .px_6()
            .pt_2()
            .pb_6()
            .gap_3()
            .child(provider_logo_for(provider, true, cx))
            .child(
                v_flex()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_xl()
                                    .font_semibold()
                                    .truncate()
                                    .child(provider.display_name.clone()),
                            )
                            .when(provider.is_official(), |title| {
                                title.when(
                                    provider
                                        .plan
                                        .as_deref()
                                        .is_none_or(|plan| plan.trim().is_empty()),
                                    |title| {
                                        title.child(pill(
                                            t!("providers.official"),
                                            colors.muted_foreground,
                                        ))
                                    },
                                )
                            })
                            .when_some(
                                provider
                                    .plan
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|plan| !plan.is_empty())
                                    .map(str::to_owned),
                                |title, plan| title.child(pill(plan, colors.muted_foreground)),
                            )
                            .when(provider.codex_primary_account, |title| {
                                title.child(pill(t!("providers.codex_primary"), colors.primary))
                            })
                            .when(provider.plugin_managed, |title| {
                                title.child(pill(t!("providers.plugin_managed"), colors.primary))
                            })
                            .when(show_status, |title| {
                                title.child(
                                    h_flex()
                                        .flex_none()
                                        .gap_1p5()
                                        .text_xs()
                                        .text_color(colors.muted_foreground)
                                        .child(status_dot(state_color))
                                        .child(state),
                                )
                            }),
                    )
                    .when(show_subtitle, |col| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .truncate()
                                .child(if provider.plugin_managed {
                                    provider
                                        .native_plugin_id
                                        .clone()
                                        .unwrap_or_else(|| provider.id.clone())
                                } else {
                                    provider
                                        .base_url
                                        .clone()
                                        .unwrap_or_else(|| provider.id.clone())
                                }),
                        )
                    }),
            )
            .child(div().flex_1())
            .when_some(provider.native_plugin_id.clone(), |header, plugin_id| {
                header.child(
                    Button::new("provider-open-plugin")
                        .ghost()
                        .small()
                        .label(t!("providers.open_plugin_detail"))
                        .on_click(move |_, _, cx| {
                            let plugin_id = plugin_id.clone();
                            cx.defer(move |cx| Console::open_plugin(plugin_id, cx));
                        }),
                )
            })
            .child(
                Segmented::new("provider-tabs")
                    .items([t!("providers.tab.models"), t!("providers.tab.connection")])
                    .selected(self.tab)
                    .on_change(cx.listener(|page, tab: &usize, window, cx| {
                        page.tab = *tab;
                        page.ensure_views(window, cx);
                        cx.notify();
                    })),
            )
    }
}

pub fn readiness(provider: &Provider, cx: &gpui_kit::App) -> (gpui_kit::Hsla, SharedString) {
    let colors = cx.theme().colors;
    if !provider.enabled {
        return (
            colors.muted_foreground,
            t!("providers.state.disabled").into(),
        );
    }
    match provider.readiness.as_str() {
        "healthy" => (colors.success, t!("providers.state.healthy").into()),
        "degraded" => (colors.warning, t!("providers.state.degraded").into()),
        other => (colors.warning, other.to_owned().into()),
    }
}

impl Render for ProvidersPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        // The empty screen links straight to presets, so wait for the catalog too.
        let waiting_for_catalog = self.selected.is_none() && store.interface.value.is_none();
        if store.providers.value.is_none() || waiting_for_catalog {
            let failure = if store.providers.value.is_none() {
                store
                    .providers
                    .error
                    .clone()
                    .filter(|_| !store.providers.loading)
            } else {
                store
                    .interface
                    .error
                    .clone()
                    .filter(|_| !store.interface.loading)
            };
            let content = match failure {
                Some(error) => placeholder(
                    IconName::TriangleAlert,
                    t!("providers.load_failed"),
                    Some(error),
                    Some(
                        Button::new("retry-providers")
                            .outline()
                            .label(t!("providers.retry"))
                            .on_click(|_, _, cx| {
                                Store::global(cx).update(cx, |store, cx| {
                                    store.refresh_all(cx);
                                    cx.notify();
                                });
                            }),
                    ),
                    cx,
                )
                .into_any_element(),
                None => placeholder(
                    IconName::LoaderCircle,
                    t!("providers.loading"),
                    None,
                    None,
                    cx,
                )
                .into_any_element(),
            };
            return div().size_full().child(content).into_any_element();
        }
        let Some(provider) = self.selected_provider(cx) else {
            let colors = cx.theme().colors;
            let presets = store
                .interface
                .value
                .as_ref()
                .map_or(&[][..], |api| api.provider_catalog.presets.as_slice());
            let custom = presets.iter().find(|preset| preset.custom_endpoint);
            let shortcuts = presets
                .iter()
                .filter(|preset| !preset.custom_endpoint && !preset.existing_only)
                .map(|preset| {
                    let id = preset.id.clone();
                    div()
                        .min_w_0()
                        .py_1()
                        .border_b_1()
                        .border_color(colors.border)
                        .child(
                            Button::new(SharedString::from(format!("connect-{id}")))
                                .ghost()
                                .w_full()
                                .h_12()
                                .px_2()
                                .accessibility_label(preset.display_name.clone())
                                .child(
                                    h_flex()
                                        .w_full()
                                        .gap_3()
                                        .child(provider_logo(&preset.icon, true, cx))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_sm()
                                                .font_medium()
                                                .truncate()
                                                .child(preset.display_name.clone()),
                                        )
                                        .child(
                                            Icon::new(IconName::ChevronRight)
                                                .small()
                                                .text_color(colors.muted_foreground),
                                        ),
                                )
                                .on_click(move |_, window, cx| {
                                    open_add_provider(Some(id.clone()), window, cx);
                                }),
                        )
                });
            let add = Button::new("first-provider")
                .outline()
                .icon(IconName::Plus)
                .label(if custom.is_some() {
                    t!("providers.custom")
                } else {
                    t!("providers.add")
                });
            let custom_id = custom.map(|preset| preset.id.clone());
            return div()
                .id("connect-provider")
                .size_full()
                .overflow_y_scroll()
                .px_8()
                .child(
                    v_flex()
                        .mx_auto()
                        .w_full()
                        // Keep both columns close enough to scan on wide displays.
                        .max_w(px(704.0))
                        .py_12()
                        .child(
                            h_flex()
                                .gap_4()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_3xl()
                                                .font_semibold()
                                                .child(t!("providers.empty_title")),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(colors.muted_foreground)
                                                .child(t!("providers.empty_detail")),
                                        ),
                                )
                                .child(
                                    svg()
                                        .path("app/paper-plane.svg")
                                        // Match the artwork's viewBox without stretching it.
                                        .w(px(176.0))
                                        .h(px(112.0))
                                        .flex_none()
                                        .text_color(colors.foreground),
                                ),
                        )
                        .child(
                            h_flex()
                                .mt_8()
                                .pb_3()
                                .border_b_1()
                                .border_color(colors.border)
                                .justify_between()
                                .child(div().font_semibold().child(t!("connection.presets")))
                                .child(add.on_click(move |_, window, cx| {
                                    open_add_provider(custom_id.clone(), window, cx);
                                })),
                        )
                        .child(div().grid().grid_cols(2).gap_x_8().children(shortcuts)),
                )
                .into_any_element();
        };
        let body = if self.tab == MODELS_TAB {
            self.models
                .get(&provider.id)
                .cloned()
                .map(IntoElement::into_any_element)
        } else {
            self.connections
                .get(&provider.id)
                .cloned()
                .map(IntoElement::into_any_element)
        };
        let header = self.render_header(provider, cx);
        h_flex()
            .size_full()
            .child(self.render_sidebar(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(header)
                    .child(div().flex_1().min_h_0().children(body)),
            )
            .into_any_element()
    }
}
