//! Native GPUI renderer for structured plugin UI views (`NativeUiView`).
//!
//! All colors come strictly from `cx.theme().colors` so plugin dashboards,
//! quota progress bars, health badges and fingerprint evidence tables match
//! light/dark desktop themes natively with zero WebView overhead.

use gpui_kit::component::{ActiveTheme as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Hsla, IntoElement, ParentElement as _, Styled as _, div,
    prelude::FluentBuilder as _, px, relative,
};

use crate::model::{NativeUiBlock, NativeUiView};
use crate::widgets::{pill, row_divider, section};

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
                    .map(|badge| pill(badge.label.clone(), tone_color(&badge.tone, cx))),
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
                            .child(title.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .child(message.clone()),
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
                            .child(card.label.clone()),
                    )
                    .child(
                        div()
                            .text_lg()
                            .font_semibold()
                            .text_color(accent)
                            .child(card.value.clone()),
                    )
                    .when_some(card.sublabel.clone(), |el, sub| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(sub),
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
                                .child(div().text_sm().child(item.label.clone()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(colors.muted_foreground)
                                        .child(item.value_text.clone()),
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
                                    .child(detail),
                            )
                        })
                }));
            section(title.clone(), None, body, cx).into_any_element()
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
                        .child(col.clone())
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
                                    .child(cell.clone())
                            })),
                    );
            }
            section(title.clone(), None, list, cx).into_any_element()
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
                                .child(kv.key.clone()),
                        )
                        .child(div().text_sm().child(kv.value.clone())),
                );
            }
            section(title.clone(), None, list, cx).into_any_element()
        }
        NativeUiBlock::Badges { title, items } => {
            let body = h_flex().flex_wrap().gap_2().px_4().py_3().children(
                items
                    .iter()
                    .map(|b| pill(b.label.clone(), tone_color(&b.tone, cx))),
            );
            section(title.clone(), None, body, cx).into_any_element()
        }
        NativeUiBlock::Text { title, body } => {
            let content = div()
                .px_4()
                .py_3()
                .text_xs()
                .text_color(colors.foreground)
                .child(body.clone());
            match title {
                Some(t) if !t.is_empty() => {
                    section(t.clone(), None, content, cx).into_any_element()
                }
                _ => content.into_any_element(),
            }
        }
    }
}
