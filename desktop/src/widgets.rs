//! Product controls shared by several pages.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::base::motion::transition;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    Anchor, AnyElement, App, ElementId, Hsla, InteractiveElement as _, IntoElement, ParentElement,
    Pixels, RenderOnce, SharedString, StatefulInteractiveElement as _, Styled, Window, div, img,
    prelude::FluentBuilder as _, px, relative, svg,
};

use crate::theme;

type ChangeHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

/// An equal-width segmented control whose selection pill slides on the
/// product move curve.
#[derive(IntoElement)]
pub struct Segmented {
    id: ElementId,
    items: Vec<SharedString>,
    selected: usize,
    segment_width: Pixels,
    on_change: Option<ChangeHandler>,
}

impl Segmented {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            items: Vec::new(),
            selected: 0,
            segment_width: px(80.0),
            on_change: None,
        }
    }

    pub fn items(mut self, items: impl IntoIterator<Item = impl Into<SharedString>>) -> Self {
        self.items = items.into_iter().map(Into::into).collect();
        self
    }

    pub fn selected(mut self, selected: usize) -> Self {
        self.selected = selected;
        self
    }

    pub fn segment_width(mut self, width: Pixels) -> Self {
        self.segment_width = width;
        self
    }

    pub fn on_change(mut self, handler: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for Segmented {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let count = self.items.len().max(1) as f32;
        let position = transition(
            (self.id.clone(), "indicator"),
            self.selected as f32,
            theme::move_transition(),
            window,
            cx,
        );
        let colors = cx.theme().colors;
        let radius = cx.theme().radius;
        let indicator = div()
            .absolute()
            .top_0()
            .bottom_0()
            .left(relative(position / count))
            .w(relative(1.0 / count))
            .rounded(radius - gpui_kit::px(1.0))
            .bg(colors.tab_active)
            .shadow_xs();
        let segments = self.items.into_iter().enumerate().map(|(index, label)| {
            let selected = index == self.selected;
            let handler = self.on_change.clone();
            div()
                .id(ElementId::NamedChild(
                    std::sync::Arc::new(self.id.clone()),
                    label.clone(),
                ))
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .w(self.segment_width)
                .px_1p5()
                .h_6()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_xs()
                .font_medium()
                .cursor_pointer()
                .text_color(if selected {
                    colors.tab_active_foreground
                } else {
                    colors.tab_foreground
                })
                .when(!selected, |segment| {
                    segment.hover(|style| style.text_color(colors.foreground))
                })
                .child(div().truncate().child(label))
                .when_some(handler, |segment, handler| {
                    segment.on_click(move |_, window, cx| handler(&index, window, cx))
                })
        });
        h_flex()
            .id(self.id.clone())
            .p_0p5()
            .rounded(radius)
            .bg(colors.tab_bar_segmented)
            .child(h_flex().relative().child(indicator).children(segments))
    }
}

/// Provider logos drawn without their own fill are tinted like text.
const TEMPLATE_PROVIDER_ICONS: &[&str] = &["openai", "baidu", "custom", "copilot"];

pub fn provider_icon_path(icon: &str) -> SharedString {
    match icon {
        "agy" => "agents/agy.svg".into(),
        "copilot" => "agents/copilot.svg".into(),
        "gemini" => "agents/gemini.svg".into(),
        "aws" | "baidu" | "claude" | "custom" | "deepseek" | "kiro" | "openai" | "opencode"
        | "openrouter" => format!("providers/{icon}.svg").into(),
        _ => "providers/custom.svg".into(),
    }
}

/// A rounded tile holding a provider or agent logo.
pub fn logo_tile(path: SharedString, template: bool, large: bool, cx: &App) -> AnyElement {
    let colors = cx.theme().colors;
    let logo: AnyElement = if template {
        svg()
            .path(path)
            .when(large, |logo| logo.size_5())
            .when(!large, |logo| logo.size_4())
            .text_color(colors.foreground)
            .into_any_element()
    } else {
        img(path)
            .when(large, |logo| logo.size_5())
            .when(!large, |logo| logo.size_4())
            .into_any_element()
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .when(large, |tile| tile.size_9().rounded_xl())
        .when(!large, |tile| tile.size_8().rounded_lg())
        .bg(colors.background)
        .border_1()
        .border_color(colors.border)
        .shadow_xs()
        .child(logo)
        .into_any_element()
}

pub fn provider_logo(icon: &str, large: bool, cx: &App) -> AnyElement {
    provider_logo_with_badge(icon, false, large, cx)
}

pub fn provider_logo_with_badge(
    icon: &str,
    plugin_managed: bool,
    large: bool,
    cx: &App,
) -> AnyElement {
    let tile = logo_tile(
        provider_icon_path(icon),
        TEMPLATE_PROVIDER_ICONS.contains(&icon),
        large,
        cx,
    );
    attach_plugin_badge(tile, plugin_managed, large, cx)
}

/// Provider tile that prefers a cached website favicon for custom providers.
pub fn provider_logo_for(provider: &crate::model::Provider, large: bool, cx: &App) -> AnyElement {
    if let Some(path) = crate::favicon::cached_path(
        &provider.id,
        &provider.icon,
        provider.website_url.as_deref(),
    ) {
        let colors = cx.theme().colors;
        let logo = img(path)
            .when(large, gpui_kit::Styled::size_5)
            .when(!large, gpui_kit::Styled::size_4)
            .rounded_sm();
        let tile = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .when(large, |tile| tile.size_9().rounded_xl())
            .when(!large, |tile| tile.size_8().rounded_lg())
            .bg(colors.background)
            .border_1()
            .border_color(colors.border)
            .shadow_xs()
            .child(logo)
            .into_any_element();
        return attach_plugin_badge(tile, provider.plugin_managed, large, cx);
    }
    provider_logo_with_badge(&provider.icon, provider.plugin_managed, large, cx)
}

/// Compact inline glyph for tabs and quota cards, preferring a cached favicon.
pub fn provider_glyph_for(
    provider: &crate::model::Provider,
    size_px: f32,
    tint: gpui_kit::Hsla,
    cx: &App,
) -> AnyElement {
    if let Some(path) = crate::favicon::cached_path(
        &provider.id,
        &provider.icon,
        provider.website_url.as_deref(),
    ) {
        return img(path)
            .size(gpui_kit::px(size_px))
            .flex_none()
            .rounded_xs()
            .into_any_element();
    }
    let _ = cx;
    let path = provider_icon_path(&provider.icon);
    if TEMPLATE_PROVIDER_ICONS.contains(&provider.icon.as_str()) {
        svg()
            .path(path)
            .size(gpui_kit::px(size_px))
            .flex_none()
            .text_color(tint)
            .into_any_element()
    } else {
        img(path)
            .size(gpui_kit::px(size_px))
            .flex_none()
            .into_any_element()
    }
}

fn attach_plugin_badge(
    tile: AnyElement,
    plugin_managed: bool,
    large: bool,
    cx: &App,
) -> AnyElement {
    if !plugin_managed {
        return tile;
    }
    let colors = cx.theme().colors;
    let badge_size = if large {
        gpui_kit::px(16.0)
    } else {
        gpui_kit::px(14.0)
    };
    let icon_size = if large {
        gpui_kit::px(10.0)
    } else {
        gpui_kit::px(9.0)
    };
    div()
        .relative()
        .flex_none()
        .child(tile)
        .child(
            div()
                .absolute()
                .bottom(gpui_kit::px(-2.0))
                .right(gpui_kit::px(-2.0))
                .flex()
                .items_center()
                .justify_center()
                .size(badge_size)
                .rounded_full()
                .bg(colors.background)
                .border_1()
                .border_color(colors.border)
                .shadow_xs()
                .child(
                    Icon::new(IconName::Puzzle)
                        .size(icon_size)
                        .text_color(colors.primary),
                ),
        )
        .into_any_element()
}

/// A small filled status dot.
pub fn status_dot(color: Hsla) -> impl IntoElement {
    div().flex_none().size_2().rounded_full().bg(color)
}

/// The title block shared by the console pages: a tinted icon badge, the
/// page title with its one-line summary, and the page's actions on the right.
pub fn page_header(
    icon: IconName,
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    actions: impl IntoElement,
    cx: &App,
) -> impl IntoElement {
    let colors = cx.theme().colors;
    h_flex()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size_9()
                .rounded_xl()
                .bg(colors.muted)
                .border_1()
                .border_color(colors.border)
                .child(
                    Icon::new(icon)
                        .size(gpui_kit::px(18.0))
                        .text_color(colors.muted_foreground),
                ),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().text_lg().font_semibold().child(title.into()))
                .when_some(subtitle, |text, subtitle| {
                    text.child(
                        div()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .truncate()
                            .child(subtitle),
                    )
                }),
        )
        .child(h_flex().flex_none().gap_2().child(actions))
}

/// A compact capsule label, tinted by its meaning.
pub fn pill(label: impl Into<SharedString>, color: Hsla) -> impl IntoElement + Styled {
    div()
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_full()
        .text_xs()
        .font_medium()
        .text_color(color)
        .bg(color.opacity(0.12))
        .child(label.into())
}

/// A subtle `?` icon that expands an explanatory popover on click and also
/// previews the explanation on hover.
pub fn help_tip(id: impl Into<SharedString>, detail: SharedString, cx: &App) -> impl IntoElement {
    let id = id.into();
    let colors = cx.theme().colors;
    let popover_id = ElementId::Name(format!("help-popover-{id}").into());
    let trigger_id = ElementId::Name(format!("help-trigger-{id}").into());
    let popover_text = detail.clone();
    Popover::new(popover_id)
        .anchor(Anchor::BottomLeft)
        .trigger(
            Button::new(trigger_id)
                .ghost()
                .xsmall()
                .compact()
                .icon(
                    Icon::new(IconName::CircleQuestionMark)
                        .size(px(13.0))
                        .text_color(colors.muted_foreground),
                )
                .tooltip(detail),
        )
        .content(move |_, _, cx| {
            div()
                .max_w(px(280.0))
                .text_xs()
                .line_height(relative(1.5))
                .text_color(cx.theme().colors.popover_foreground)
                .child(popover_text.clone())
        })
}

/// A label whose explanation can be expanded from an inline `?` button.
fn explained(label: SharedString, detail: Option<SharedString>, cx: &App) -> impl IntoElement {
    // Section titles and row labels can repeat on a page; the explanation
    // tells them apart, so hover state is never shared.
    let id = format!(
        "explained-{label}-{}",
        detail.as_deref().unwrap_or_default()
    );
    h_flex()
        .items_center()
        .gap_1()
        .min_w_0()
        .child(
            div()
                .id(ElementId::Name(id.clone().into()))
                .truncate()
                .child(label),
        )
        .when_some(detail, |label, detail| {
            label.child(help_tip(id, detail, cx))
        })
}

/// A titled group of settings rows. The title is a quiet label; its
/// explanation expands from an inline `?` icon when present.
pub fn section(
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    body: impl IntoElement,
    cx: &App,
) -> impl IntoElement {
    let colors = cx.theme().colors;
    v_flex()
        .gap_1p5()
        .child(
            div()
                .px_1()
                .text_xs()
                .font_semibold()
                .text_color(colors.muted_foreground)
                .child(explained(title.into(), detail, cx)),
        )
        .child(
            v_flex()
                .rounded_xl()
                .overflow_hidden()
                .border_1()
                .border_color(colors.border)
                .bg(colors.group_box)
                .shadow_xs()
                .child(body),
        )
}

/// One row inside a [`section`]: the label on the left, its control on the
/// right. The explanation expands from an inline `?` icon when present.
pub fn setting_row(
    label: impl Into<SharedString>,
    detail: Option<SharedString>,
    control: impl IntoElement,
    cx: &App,
) -> impl IntoElement {
    h_flex()
        .gap_4()
        .px_4()
        .min_h_10()
        .py_1p5()
        .justify_between()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .child(explained(label.into(), detail, cx)),
        )
        .child(div().flex_none().child(control))
}

/// A thin divider between [`setting_row`]s.
pub fn row_divider(cx: &App) -> impl IntoElement {
    div().mx_4().h_px().bg(cx.theme().colors.border)
}

/// A quiet monochrome tile whose icon reflects a plugin's primary capability.
pub fn plugin_icon_tile(kinds: &[String], large: bool, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors;
    let icon = if kinds.iter().any(|kind| kind == "probe") {
        IconName::ScanSearch
    } else if kinds.iter().any(|kind| kind == "provider") {
        IconName::Server
    } else if kinds.iter().any(|kind| kind == "middleware") {
        IconName::Shield
    } else if kinds.iter().any(|kind| kind == "observer") {
        IconName::Activity
    } else if kinds.iter().any(|kind| kind == "agent") {
        IconName::Bot
    } else if kinds.iter().any(|kind| kind == "tools") {
        IconName::Wrench
    } else {
        IconName::Puzzle
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .when(large, |tile| tile.size_10().rounded(px(9.0)))
        .when(!large, |tile| tile.size(px(34.0)).rounded(px(7.0)))
        .bg(colors.muted)
        .border_1()
        .border_color(colors.border)
        .child(
            Icon::new(icon)
                .size(px(if large { 18.0 } else { 16.0 }))
                .text_color(colors.foreground.opacity(0.76)),
        )
}
