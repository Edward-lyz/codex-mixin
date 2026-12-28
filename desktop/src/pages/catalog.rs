//! Read-only gateway IDs from saved settings. Route targets and the provider
//! editor's upstream IDs can differ from the IDs clients see at /v1/models.

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px, uniform_list,
};
use rust_i18n::t;
use serde::Deserialize;

use super::{models::format_context, placeholder};
use crate::cli::CliResult;
use crate::model::ProviderModel;
use crate::store::query;
use crate::tr;

#[derive(Deserialize)]
struct CatalogModel {
    #[serde(flatten)]
    model: ProviderModel,
    owned_by: Option<String>,
    supports_web_search: Option<bool>,
}

impl CatalogModel {
    fn matches(&self, search: &str) -> bool {
        search.is_empty()
            || self.model.id.to_lowercase().contains(search)
            || self
                .model
                .display_name
                .as_deref()
                .is_some_and(|name| name.to_lowercase().contains(search))
            || self
                .owned_by
                .as_deref()
                .is_some_and(|owner| owner.to_lowercase().contains(search))
    }

    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(name) = &self.model.display_name
            && name != &self.model.id
        {
            parts.push(name.clone());
        }
        if let Some(tokens) = self.model.context_window.filter(|tokens| *tokens > 0) {
            parts.push(t!("catalog.context", size = format_context(tokens)).into_owned());
        }
        for (supported, label) in [
            (self.model.supports_image, t!("models.capability.image")),
            (
                self.model.supports_function_tools,
                t!("models.capability.tools"),
            ),
            (
                self.model.supports_thinking,
                t!("models.capability.thinking"),
            ),
            (self.supports_web_search, t!("catalog.web_search")),
        ] {
            if supported == Some(true) {
                parts.push(label.into_owned());
            }
        }
        parts.join(" \u{00b7} ")
    }

    fn row(&self, cx: &App) -> AnyElement {
        let colors = cx.theme().colors;
        let id = self.model.id.clone();
        let copy = tr!("catalog.copy", id = &id);
        let summary = self.summary();
        let tooltip = SharedString::from(
            [
                id.as_str(),
                self.owned_by.as_deref().unwrap_or_default(),
                &summary,
            ]
            .into_iter()
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        );
        h_flex()
            .id(SharedString::from(format!("catalog-model-{id}")))
            .w_full()
            .h(px(56.0))
            .px_2()
            .gap_2()
            .rounded(cx.theme().radius)
            .hover(|style| style.bg(colors.list_hover))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .child(id.clone()),
                            )
                            .when_some(self.owned_by.clone(), |row, owner| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .max_w(px(144.0))
                                        .truncate()
                                        .text_xs()
                                        .text_color(colors.muted_foreground)
                                        .child(owner),
                                )
                            }),
                    )
                    .when(!summary.is_empty(), |column| {
                        column.child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(summary),
                        )
                    }),
            )
            .child(
                div().flex_none().child(
                    Button::new(SharedString::from(format!("copy-catalog-model-{id}")))
                        .ghost()
                        .small()
                        .icon(IconName::Copy)
                        .accessibility_label(copy.clone())
                        .tooltip(copy)
                        .on_click(move |_, window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(id.clone()));
                            window
                                .push_notification(Notification::success(t!("catalog.copied")), cx);
                        }),
                ),
            )
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .into_any_element()
    }
}

struct Catalog {
    search: Entity<InputState>,
    result: Option<CliResult<Arc<[CatalogModel]>>>,
    _subscription: Subscription,
}

impl Catalog {
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.result = None;
        cx.notify();
        let task = query(vec!["models".into(), "--json".into()], cx);
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |view, cx| {
                view.result = Some(result);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn results(&self, cx: &Context<Self>) -> AnyElement {
        let models = match &self.result {
            None => {
                return placeholder(
                    IconName::LoaderCircle,
                    t!("catalog.loading"),
                    None,
                    None,
                    cx,
                )
                .into_any_element();
            }
            Some(Err(error)) => {
                return placeholder(
                    IconName::TriangleAlert,
                    t!("catalog.failed"),
                    Some(error.message.clone().into()),
                    Some(
                        Button::new("retry-catalog")
                            .label(t!("providers.retry"))
                            .on_click(cx.listener(|view, _, _, cx| view.reload(cx))),
                    ),
                    cx,
                )
                .into_any_element();
            }
            Some(Ok(models)) if models.is_empty() => {
                return placeholder(
                    IconName::Layers,
                    t!("catalog.empty"),
                    Some(tr!("catalog.empty_detail")),
                    None,
                    cx,
                )
                .into_any_element();
            }
            Some(Ok(models)) => Arc::clone(models),
        };
        let filter = self.search.read(cx).value().trim().to_lowercase();
        let visible: Vec<_> = models
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.matches(&filter).then_some(i))
            .collect();
        if visible.is_empty() {
            return placeholder(IconName::Search, t!("models.no_results"), None, None, cx)
                .into_any_element();
        }
        uniform_list("catalog-models", visible.len(), move |range, _, cx| {
            range
                .filter_map(|i| visible.get(i).and_then(|index| models.get(*index)))
                .map(|item| item.row(cx))
                .collect::<Vec<_>>()
        })
        .size_full()
        .into_any_element()
    }
}

impl Render for Catalog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let loading = self.result.is_none();
        v_flex()
            .size_full()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child(t!("catalog.hint")),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.search)
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).small()),
                        ),
                    )
                    .child(
                        Button::new("reload-catalog")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .accessibility_label(tr!("catalog.refresh"))
                            .tooltip(tr!("catalog.refresh"))
                            .loading(loading)
                            .disabled(loading)
                            .on_click(cx.listener(|view, _, _, cx| view.reload(cx))),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.results(cx)))
    }
}

pub(super) fn open(window: &mut Window, cx: &mut App) {
    let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("catalog.search")));
    let view = cx.new(|cx| {
        let subscription = cx.subscribe(&search, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let mut catalog = Catalog {
            search: search.clone(),
            result: None,
            _subscription: subscription,
        };
        catalog.reload(cx);
        catalog
    });
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .centered()
            .w(px(640.0))
            .title(tr!("catalog.title"))
            .child(div().h(px(390.0)).child(view.clone()))
    });
    window.on_next_frame(move |window, cx| search.update(cx, |input, cx| input.focus(window, cx)));
}
