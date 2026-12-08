//! Providers page: the provider list on the left and the selected
//! provider's models or connection settings on the right.

use std::collections::HashMap;

use gpui_kit::App;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AppContext as _, Context, ElementId, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, prelude::FluentBuilder as _,
};
use rust_i18n::t;

use super::connection::{ConnectionView, confirm_remove_provider, open_add_provider};
use super::is_busy;
use super::models::ModelsView;
use super::placeholder;
use crate::console::Console;
use crate::model::Provider;
use crate::store::Store;
use crate::tr;
use crate::widgets::{Segmented, pill, provider_logo_for, status_dot};

const MODELS_TAB: usize = 0;
const CONNECTION_TAB: usize = 1;

pub struct ProvidersPage {
    store: Entity<Store>,
    selected: Option<String>,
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
        let providers = self.providers(cx).to_vec();
        let still_listed = self
            .selected
            .as_ref()
            .is_some_and(|id| providers.iter().any(|provider| &provider.id == id));
        if !still_listed {
            self.selected = providers.first().map(|provider| provider.id.clone());
        }
        self.models
            .retain(|id, _| providers.iter().any(|provider| &provider.id == id));
        self.connections
            .retain(|id, _| providers.iter().any(|provider| &provider.id == id));
        for provider in providers {
            if let Some(view) = self.models.get(&provider.id) {
                view.update(cx, |view, cx| view.sync(provider.clone(), window, cx));
            }
            if let Some(view) = self.connections.get(&provider.id) {
                view.update(cx, |view, cx| view.sync(provider.clone(), cx));
            }
        }
        self.ensure_views(window, cx);
        cx.notify();
    }

    fn ensure_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.selected_provider(cx).cloned() else {
            return;
        };
        if self.tab == MODELS_TAB && !self.models.contains_key(&provider.id) {
            let id = provider.id.clone();
            let view = cx.new(|cx| ModelsView::new(provider, window, cx));
            self.models.insert(id, view);
        } else if self.tab == CONNECTION_TAB && !self.connections.contains_key(&provider.id) {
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

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        // The backend advertises which rows can be removed; the default ChatGPT
        // account is an ordinary instance now, so it is no longer always built in.
        let removable = self
            .selected_provider(cx)
            .filter(|provider| provider.supports_action("remove"))
            .map(|provider| (provider.id.clone(), provider.display_name.clone()));
        let can_remove = removable.is_some() && !is_busy(cx);
        let rows = self.providers(cx).iter().map(|provider| {
            let selected = self.selected.as_ref() == Some(&provider.id);
            let id = provider.id.clone();
            let (dot, state) = readiness(provider, cx);
            let enabled = provider.enabled;
            h_flex()
                .id(ElementId::Name(format!("provider-{}", provider.id).into()))
                .relative()
                .overflow_hidden()
                .gap_2p5()
                .px_2p5()
                .py_1p5()
                .rounded_lg()
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .cursor_pointer()
                .when(selected, |row| {
                    row.bg(colors.group_box)
                        .border_color(colors.border)
                        .shadow_xs()
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .top(gpui_kit::px(6.0))
                                .bottom(gpui_kit::px(6.0))
                                .w(gpui_kit::px(2.5))
                                .rounded_r(gpui_kit::px(2.0))
                                .bg(colors.primary),
                        )
                })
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
                                .font_medium()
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
            .bg(colors.muted.opacity(0.35))
            .child(
                h_flex()
                    .pl_4()
                    .pr_2()
                    .pt_2()
                    .pb_1()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(colors.muted_foreground)
                            .child(t!("console.page.providers")),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .rounded_md()
                            .border_1()
                            .border_color(colors.input)
                            .bg(colors.group_box)
                            .shadow_xs()
                            .overflow_hidden()
                            .child(
                                Button::new("add-provider")
                                    .ghost()
                                    .small()
                                    .rounded_none()
                                    .icon(IconName::Plus)
                                    .tooltip(tr!("providers.add"))
                                    .on_click(|_, window, cx| open_add_provider(window, cx)),
                            )
                            .child(div().w_px().h_4().bg(colors.border))
                            .child(
                                Button::new("remove-selected-provider")
                                    .ghost()
                                    .small()
                                    .rounded_none()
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
            .child(
                v_flex()
                    .id("provider-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_2()
                    .gap_1()
                    .children(rows),
            )
    }

    fn render_header(&self, provider: &Provider, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let (state_color, state) = readiness(provider, cx);
        let state_label: SharedString = if provider.is_healthy() {
            t!("providers.ready").into()
        } else {
            state
        };
        h_flex()
            .px_6()
            .pt_2()
            .pb_3p5()
            .mb_1()
            .gap_3()
            .border_b_1()
            .border_color(colors.border.opacity(0.65))
            .child(provider_logo_for(provider, true, cx))
            .child(
                v_flex()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_lg()
                                    .font_semibold()
                                    .truncate()
                                    .child(provider.display_name.clone()),
                            )
                            .when(provider.is_official(), |title| {
                                title.child(pill(t!("providers.official"), colors.muted_foreground))
                            })
                            .when(provider.plugin_managed, |title| {
                                title.child(pill(t!("providers.plugin_managed"), colors.primary))
                            })
                            .child(pill(state_label, state_color)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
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
                    ),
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
        if store.providers.value.is_none() {
            let content = match store.providers.error.clone() {
                Some(error) => placeholder(
                    IconName::TriangleAlert,
                    t!("providers.load_failed"),
                    Some(error),
                    None,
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
        let Some(provider) = self.selected_provider(cx).cloned() else {
            let add = Button::new("first-provider")
                .label(t!("providers.add"))
                .on_click(|_, window, cx| open_add_provider(window, cx));
            return h_flex()
                .size_full()
                .child(self.render_sidebar(cx))
                .child(placeholder(
                    IconName::Plug,
                    t!("providers.empty_title"),
                    Some(t!("providers.empty_detail").into()),
                    Some(add),
                    cx,
                ))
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
        h_flex()
            .size_full()
            .child(self.render_sidebar(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.render_header(&provider, cx))
                    .child(div().flex_1().min_h_0().children(body)),
            )
            .into_any_element()
    }
}
