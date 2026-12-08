//! Native GPUI renderer for structured plugin UI views (`NativeUiView`).
//!
//! All colors come strictly from `cx.theme().colors` so plugin dashboards,
//! quota progress bars, health badges and fingerprint evidence tables match
//! light/dark desktop themes natively with zero WebView overhead.

use std::collections::HashMap;
use std::sync::LazyLock;

use gpui_kit::component::{ActiveTheme as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Hsla, IntoElement, ParentElement as _, SharedString, Styled as _, div,
    prelude::FluentBuilder as _, px, relative,
};

use crate::model::{NativeUiBlock, NativeUiView};
use crate::widgets::{pill, row_divider, section};

static PLUGIN_TEXT_ZH: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../panel/assets/plugin_text_zh.json")).unwrap_or_default()
});

pub(crate) fn plugin_text(text: &str) -> SharedString {
    if rust_i18n::locale().starts_with("zh") {
        if let Some(translated) = PLUGIN_TEXT_ZH.get(text) {
            return translated.clone().into();
        }
        for (source, translated) in PLUGIN_TEXT_ZH.iter() {
            if let Some((prefix, suffix)) = source.split_once("{0}")
                && let Some(value) = text
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.strip_suffix(suffix))
                && !value.is_empty()
            {
                return translated.replacen("{0}", value, 1).into();
            }
        }
    }
    text.to_owned().into()
}

fn tone_color(tone: &str, cx: &App) -> Hsla {
    let colors = cx.theme().colors;
    match tone {
        "success" => colors.success,
        "warning" => colors.warning,
        "danger" => colors.danger,
        "primary" => colors.primary,
        _ => colors.muted_foreground,
    }
}

pub fn render_ui_view(view: &NativeUiView, cx: &App) -> AnyElement {
    let mut column = v_flex().gap_3();
    if !view.badges.is_empty() {
        column = column.child(
            h_flex().flex_wrap().gap_2().children(
                view.badges
                    .iter()
                    .map(|badge| pill(plugin_text(&badge.label), tone_color(&badge.tone, cx))),
            ),
        );
    }
    for block in &view.blocks {
        column = column.child(render_block(block, cx));
    }
    column.into_any_element()
}

fn render_block(block: &NativeUiBlock, cx: &App) -> AnyElement {
    let colors = cx.theme().colors;
    match block {
        NativeUiBlock::Notice {
            title,
            message,
            tone,
        } => div()
            .px_4()
            .py_3()
            .rounded_md()
            .bg(colors.secondary)
            .border_1()
            .border_color(tone_color(tone, cx).opacity(0.4))
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .text_color(tone_color(tone, cx))
                            .child(plugin_text(title)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .child(plugin_text(message)),
                    ),
            )
            .into_any_element(),
        NativeUiBlock::SummaryCards { cards } => h_flex()
            .flex_wrap()
            .gap_3()
            .children(cards.iter().map(|card| {
                let accent = tone_color(&card.tone, cx);
                v_flex()
                    .flex_1()
                    .min_w(px(140.0))
                    .px_3()
                    .py_2p5()
                    .rounded_md()
                    .bg(colors.secondary)
                    .border_1()
                    .border_color(colors.border)
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .child(plugin_text(&card.label)),
                    )
                    .child(
                        div()
                            .text_lg()
                            .font_semibold()
                            .text_color(accent)
                            .child(plugin_text(&card.value)),
                    )
                    .when_some(card.sublabel.clone(), |el, sub| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(plugin_text(&sub)),
                        )
                    })
            }))
            .into_any_element(),
        NativeUiBlock::ProgressList { title, items } => {
            let body = v_flex()
                .px_4()
                .py_3()
                .gap_3()
                .children(items.iter().map(|item| {
                    let ratio = item.ratio.clamp(0.0, 1.0);
                    let fill = tone_color(&item.tone, cx);
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .justify_between()
                                .gap_2()
                                .child(div().text_sm().child(plugin_text(&item.label)))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(colors.muted_foreground)
                                        .child(plugin_text(&item.value_text)),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(6.0))
                                .rounded_full()
                                .bg(colors.border)
                                .overflow_hidden()
                                .child(div().h_full().w(relative(ratio)).rounded_full().bg(fill)),
                        )
                        .when_some(item.detail.clone(), |el, detail| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(plugin_text(&detail)),
                            )
                        })
                }));
            section(plugin_text(title), None, body, cx).into_any_element()
        }
        NativeUiBlock::Table {
            title,
            columns,
            rows,
        } => {
            let header = h_flex()
                .px_4()
                .py_2()
                .gap_2()
                .children(columns.iter().map(|col| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .font_medium()
                        .text_color(colors.muted_foreground)
                        .child(plugin_text(col))
                }));
            let mut list = v_flex().child(header);
            for row in rows {
                list = list
                    .child(row_divider(cx))
                    .child(
                        h_flex()
                            .px_4()
                            .py_2()
                            .gap_2()
                            .children(row.iter().map(|cell| {
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(colors.foreground)
                                    .child(plugin_text(cell))
                            })),
                    );
            }
            section(plugin_text(title), None, list, cx).into_any_element()
        }
        NativeUiBlock::KeyValues { title, items } => {
            let mut list = v_flex();
            for (idx, kv) in items.iter().enumerate() {
                if idx > 0 {
                    list = list.child(row_divider(cx));
                }
                list = list.child(
                    h_flex()
                        .px_4()
                        .py_2()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .text_sm()
                                .text_color(colors.muted_foreground)
                                .child(plugin_text(&kv.key)),
                        )
                        .child(div().text_sm().child(plugin_text(&kv.value))),
                );
            }
            section(plugin_text(title), None, list, cx).into_any_element()
        }
        NativeUiBlock::Badges { title, items } => {
            let body = h_flex().flex_wrap().gap_2().px_4().py_3().children(
                items
                    .iter()
                    .map(|b| pill(plugin_text(&b.label), tone_color(&b.tone, cx))),
            );
            section(plugin_text(title), None, body, cx).into_any_element()
        }
        NativeUiBlock::Text { title, body } => {
            let content = div()
                .px_4()
                .py_3()
                .text_xs()
                .text_color(colors.foreground)
                .child(plugin_text(body));
            match title {
                Some(t) if !t.is_empty() => {
                    section(plugin_text(t), None, content, cx).into_any_element()
                }
                _ => content.into_any_element(),
            }
        }
    }
}
