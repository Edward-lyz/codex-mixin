//! Native Mixin plugin management tab inside the GPUI desktop shell.

use std::collections::BTreeMap;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _,
    SharedString, Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use rust_i18n::t;

use super::super::is_busy;
use crate::cli::Secret;
use crate::model::{
    NativeHealthRecord, NativeMarketEntry, NativePluginConfigView, NativePluginStatus,
    NativePluginSummary, NativeUiView,
};
use crate::sdui::render_ui_view;
use crate::store::{Change, Snapshot, Store, query};
use crate::tr;
use crate::widgets::{Segmented, pill, row_divider, section, setting_row};

const NATIVE_SECRETS_ENV: &str = "CODEX_MIXIN_DESKTOP_PLUGIN_SECRETS";

#[derive(Clone, Copy, Eq, PartialEq)]
enum NativeSubTab {
    Market,
    Installed,
    Health,
}

pub(super) struct NativePluginsState {
    pub(super) status: Snapshot<NativePluginStatus>,
    pub(super) market: Snapshot<Vec<NativeMarketEntry>>,
    pub(super) search: Entity<InputState>,
    pub(super) query: String,
    sub_tab: NativeSubTab,
    selected_id: Option<String>,
    detail_view: Snapshot<NativeUiView>,
    detail_config: Snapshot<NativePluginConfigView>,
}

impl NativePluginsState {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<super::PluginsPage>,
    ) -> (Self, Subscription) {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("plugins.native_search_hint")));
        let sub = cx.subscribe(&search, |page, _, event, cx| match event {
            InputEvent::PressEnter { .. } => {
                page.native.query = page.native.search.read(cx).value().trim().to_owned();
                page.load_native_market(cx);
            }
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        let state = Self {
            status: Snapshot::default(),
            market: Snapshot::default(),
            search,
            query: String::new(),
            sub_tab: NativeSubTab::Market,
            selected_id: None,
            detail_view: Snapshot::default(),
            detail_config: Snapshot::default(),
        };
        (state, sub)
    }
}

impl super::PluginsPage {
    pub(super) fn reload_native_status(&mut self, cx: &mut Context<Self>) {
        if !self.native.status.begin() {
            return;
        }
        let task = query::<NativePluginStatus>(
            vec![
                "plugin".to_owned(),
                "native".to_owned(),
                "status".to_owned(),
                "--json".to_owned(),
            ],
            cx,
        );
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |page, cx| {
                if page.native.status.finish(result) {
                    page.reload_native_status(cx);
                }
                if let Some(id) = page.native.selected_id.clone() {
                    let still_installed = page
                        .native
                        .status
                        .value
                        .as_ref()
                        .is_some_and(|s| s.plugins.iter().any(|p| p.id == id));
                    if still_installed {
                        page.load_native_detail(&id, cx);
                    } else {
                        page.native.selected_id = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn load_native_market(&mut self, cx: &mut Context<Self>) {
        if !self.native.market.begin() {
            return;
        }
        let task = query::<Vec<NativeMarketEntry>>(
            vec![
                "plugin".to_owned(),
                "native".to_owned(),
                "market".to_owned(),
                format!("--query={}", self.native.query),
                "--json".to_owned(),
            ],
            cx,
        );
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |page, cx| {
                if page.native.market.finish(result) {
                    page.load_native_market(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn load_native_detail(&mut self, id: &str, cx: &mut Context<Self>) {
        let plugin_id = id.to_owned();
        if self.native.detail_view.begin() {
            let task = query::<NativeUiView>(
                vec![
                    "plugin".to_owned(),
                    "native".to_owned(),
                    "view".to_owned(),
                    format!("--id={plugin_id}"),
                    "--json".to_owned(),
                ],
                cx,
            );
            let expected = plugin_id.clone();
            cx.spawn(async move |view, cx| {
                let result = task.await;
                let _ = view.update(cx, |page, cx| {
                    if page.native.selected_id.as_deref() == Some(expected.as_str())
                        && page.native.detail_view.finish(result)
                    {
                        page.load_native_detail(&expected, cx);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        if self.native.detail_config.begin() {
            let task = query::<NativePluginConfigView>(
                vec![
                    "plugin".to_owned(),
                    "native".to_owned(),
                    "config".to_owned(),
                    "get".to_owned(),
                    format!("--id={plugin_id}"),
                    "--json".to_owned(),
                ],
                cx,
            );
            let expected = plugin_id;
            cx.spawn(async move |view, cx| {
                let result = task.await;
                let _ = view.update(cx, |page, cx| {
                    if page.native.selected_id.as_deref() == Some(expected.as_str()) {
                        let _ = page.native.detail_config.finish(result);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn apply_native(&mut self, change: Change, cx: &mut Context<Self>) {
        if is_busy(cx) {
            return;
        }
        let task = Store::global(cx).update(cx, |store, cx| store.run(change, cx));
        cx.spawn(async move |view, cx| {
            let _ = task.await;
            let _ = view.update(cx, |page, cx| {
                page.reload_native_status(cx);
                page.load_native_market(cx);
            });
        })
        .detach();
    }

    pub(super) fn render_native_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors;
        let Some(status) = self.native.status.value.clone() else {
            return div()
                .px_4()
                .py_6()
                .text_sm()
                .text_color(colors.muted_foreground)
                .child(
                    self.native
                        .status
                        .error
                        .clone()
                        .unwrap_or_else(|| tr!("plugins.loading")),
                )
                .into_any_element();
        };

        if let Some(selected_id) = self.native.selected_id.clone()
            && let Some(plugin) = status.plugins.iter().find(|p| p.id == selected_id)
        {
            return self.render_native_detail(plugin, cx);
        }

        let sub_tabs = Segmented::new("native-plugin-subtabs")
            .items([
                t!("plugins.market_tab"),
                t!("plugins.installed_tab"),
                t!("plugins.native_health_tab"),
            ])
            .selected(match self.native.sub_tab {
                NativeSubTab::Market => 0,
                NativeSubTab::Installed => 1,
                NativeSubTab::Health => 2,
            })
            .on_change(cx.listener(|page, selected, _, cx| {
                page.native.sub_tab = match *selected {
                    0 => NativeSubTab::Market,
                    1 => NativeSubTab::Installed,
                    _ => NativeSubTab::Health,
                };
                cx.notify();
            }));

        let body = match self.native.sub_tab {
            NativeSubTab::Market => self.render_native_market(cx),
            NativeSubTab::Installed => self.render_native_installed(&status.plugins, cx),
            NativeSubTab::Health => render_native_health(&status.health, cx),
        };

        v_flex()
            .gap_4()
            .child(render_native_runtime(&status, cx))
            .child(h_flex().child(sub_tabs))
            .child(body)
            .into_any_element()
    }

    fn render_native_market(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors;
        let busy = is_busy(cx);
        let typed = self.native.search.read(cx).value().trim().to_owned();
        let toolbar = h_flex()
            .gap_2()
            .px_4()
            .py_3()
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .child(Input::new(&self.native.search).small().cleanable(true)),
            )
            .child(
                Button::new("native-market-search")
                    .secondary()
                    .small()
                    .label(t!("plugins.search"))
                    .disabled(self.native.market.loading)
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.native.query = page.native.search.read(cx).value().trim().to_owned();
                        page.load_native_market(cx);
                    })),
            )
            .when(!typed.is_empty(), |row| {
                let source = typed.clone();
                row.child(
                    Button::new("native-direct-install")
                        .primary()
                        .small()
                        .label(t!("plugins.install"))
                        .disabled(busy)
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.apply_native(
                                Change::new(
                                    t!("plugins.install"),
                                    [
                                        "plugin",
                                        "native",
                                        "install",
                                        &format!("--source={source}"),
                                        "--json",
                                    ],
                                ),
                                cx,
                            );
                        })),
                )
            });

        let entries = self.native.market.value.as_deref().unwrap_or(&[]);
        let mut content = v_flex().child(toolbar);
        if let Some(error) = &self.native.market.error {
            content = content.child(
                div()
                    .px_4()
                    .pb_3()
                    .text_sm()
                    .text_color(colors.danger)
                    .child(error.clone()),
            );
        } else if entries.is_empty() && !self.native.market.loading {
            content = content.child(
                div()
                    .px_4()
                    .pb_3()
                    .text_sm()
                    .text_color(colors.muted_foreground)
                    .child(t!("plugins.no_results")),
            );
        } else {
            for entry in entries {
                let id = entry.id.clone();
                let desc = localized_desc(&entry.description, entry.description_zh.as_deref());
                let runtime_tag = runtime_badge_label(&entry.runtime);
                let action = Button::new(SharedString::from(format!("np-install-{}", entry.id)))
                    .small()
                    .when(!entry.installed, ButtonVariants::primary)
                    .when(entry.installed, ButtonVariants::secondary)
                    .label(if entry.installed {
                        t!("plugins.installed")
                    } else {
                        t!("plugins.install")
                    })
                    .disabled(busy || entry.installed)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.apply_native(
                            Change::new(
                                t!("plugins.install"),
                                [
                                    "plugin",
                                    "native",
                                    "install",
                                    &format!("--source={id}"),
                                    "--json",
                                ],
                            ),
                            cx,
                        );
                    }));
                let kinds = entry.kinds.join(", ");
                content = content.child(row_divider(cx)).child(setting_row(
                    format!("{} ({})", entry.name, entry.version),
                    Some(format!("{desc} \u{b7} {runtime_tag} \u{b7} {kinds}").into()),
                    action,
                    cx,
                ));
            }
        }
        section(t!("plugins.native_market_section"), None, content, cx).into_any_element()
    }

    fn render_native_installed(
        &self,
        plugins: &[NativePluginSummary],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        let busy = is_busy(cx);
        if plugins.is_empty() {
            return section(
                t!("plugins.installed_section"),
                None,
                div()
                    .px_4()
                    .py_3()
                    .text_sm()
                    .text_color(colors.muted_foreground)
                    .child(t!("plugins.none_installed")),
                cx,
            )
            .into_any_element();
        }
        let mut list = v_flex();
        for (idx, plugin) in plugins.iter().enumerate() {
            if idx > 0 {
                list = list.child(row_divider(cx));
            }
            let id_detail = plugin.id.clone();
            let id_toggle = plugin.id.clone();
            let id_remove = plugin.id.clone();
            let enabled = plugin.enabled;
            let desc = localized_desc(&plugin.description, plugin.description_zh.as_deref());
            let controls = h_flex()
                .gap_2()
                .child(pill(
                    runtime_badge_label(&plugin.runtime),
                    if plugin.runtime == "declarative" {
                        colors.primary
                    } else {
                        colors.muted_foreground
                    },
                ))
                .child(
                    Button::new(SharedString::from(format!("np-open-{}", plugin.id)))
                        .secondary()
                        .small()
                        .label(t!("plugins.native_details"))
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.native.selected_id = Some(id_detail.clone());
                            page.load_native_detail(&id_detail, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("np-toggle-{}", plugin.id)))
                        .ghost()
                        .small()
                        .label(if enabled {
                            t!("plugins.native_disable")
                        } else {
                            t!("plugins.native_enable")
                        })
                        .disabled(busy)
                        .on_click(cx.listener(move |page, _, _, cx| {
                            let cmd = if enabled { "disable" } else { "enable" };
                            page.apply_native(
                                Change::new(
                                    if enabled {
                                        t!("plugins.native_disable")
                                    } else {
                                        t!("plugins.native_enable")
                                    },
                                    [
                                        "plugin",
                                        "native",
                                        cmd,
                                        &format!("--id={id_toggle}"),
                                        "--json",
                                    ],
                                ),
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("np-remove-{}", plugin.id)))
                        .ghost()
                        .small()
                        .label(t!("plugins.remove"))
                        .disabled(busy)
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.apply_native(
                                Change::new(
                                    t!("plugins.remove"),
                                    [
                                        "plugin",
                                        "native",
                                        "remove",
                                        &format!("--id={id_remove}"),
                                        "--json",
                                    ],
                                ),
                                cx,
                            );
                        })),
                );
            list = list.child(setting_row(
                format!("{} ({})", plugin.name, plugin.version),
                Some(desc.into()),
                controls,
                cx,
            ));
        }
        section(t!("plugins.installed_section"), None, list, cx).into_any_element()
    }

    fn render_native_detail(
        &self,
        plugin: &NativePluginSummary,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        let busy = is_busy(cx);
        let plugin_id = plugin.id.clone();
        let plugin_for_cfg = plugin.clone();
        let cfg_snapshot = self.native.detail_config.value.clone();

        let header_actions = h_flex()
            .gap_2()
            .child(
                Button::new("np-detail-back")
                    .ghost()
                    .small()
                    .label(t!("plugins.native_back"))
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.native.selected_id = None;
                        cx.notify();
                    })),
            )
            .when(!plugin.manifest.settings_schema.is_empty(), |row| {
                let p = plugin_for_cfg.clone();
                let c = cfg_snapshot.clone();
                row.child(
                    Button::new("np-detail-config")
                        .secondary()
                        .small()
                        .label(t!("plugins.native_configure"))
                        .disabled(busy)
                        .on_click(cx.listener(move |page, _, window, cx| {
                            page.open_native_config_dialog(&p, c.as_ref(), window, cx);
                        })),
                )
            })
            .when(plugin.mixin_provider_id.is_some(), |row| {
                let id = plugin_id.clone();
                row.child(
                    Button::new("np-detail-sync")
                        .secondary()
                        .small()
                        .label(t!("plugins.sync"))
                        .disabled(busy)
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.apply_native(
                                Change::new(
                                    t!("plugins.sync"),
                                    ["plugin", "native", "sync", &format!("--id={id}"), "--json"],
                                ),
                                cx,
                            );
                        })),
                )
            });

        let mut column = v_flex().gap_4().child(section(
            format!("{} ({})", plugin.name, plugin.version),
            None,
            setting_row(
                localized_desc(&plugin.description, plugin.description_zh.as_deref()),
                Some(plugin.source.clone().into()),
                header_actions,
                cx,
            ),
            cx,
        ));

        if let Some(view) = &self.native.detail_view.value {
            column = column.child(render_ui_view(view, cx));
        } else if let Some(error) = &self.native.detail_view.error {
            column = column.child(
                div()
                    .text_sm()
                    .text_color(colors.danger)
                    .child(error.clone()),
            );
        } else {
            column = column.child(
                div()
                    .text_sm()
                    .text_color(colors.muted_foreground)
                    .child(t!("plugins.loading")),
            );
        }

        let simple_actions: Vec<_> = plugin
            .manifest
            .ui
            .actions
            .iter()
            .filter(|a| !a.requires_target_model)
            .cloned()
            .collect();
        if !simple_actions.is_empty() {
            let row = h_flex().flex_wrap().gap_2().px_4().py_3().children(
                simple_actions.into_iter().map(|act| {
                    let id = plugin.id.clone();
                    let act_id = act.id.clone();
                    let label = act.label.clone();
                    Button::new(SharedString::from(format!("np-act-{}", act.id)))
                        .small()
                        .when(act.primary, ButtonVariants::primary)
                        .when(!act.primary, ButtonVariants::secondary)
                        .label(act.label)
                        .disabled(busy)
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.apply_native(
                                Change::new(
                                    label.clone(),
                                    [
                                        "plugin",
                                        "native",
                                        "action",
                                        &format!("--id={id}"),
                                        &format!("--action={act_id}"),
                                        "--json",
                                    ],
                                ),
                                cx,
                            );
                        }))
                }),
            );
            column = column.child(section(t!("plugins.native_actions_section"), None, row, cx));
        }

        if plugin
            .manifest
            .capabilities
            .probe
            .as_ref()
            .is_some_and(|p| p.enabled)
        {
            column = column.child(self.render_probe_targets(&plugin.id, cx));
        }
        column.into_any_element()
    }

    fn render_probe_targets(&self, plugin_id: &str, cx: &mut Context<Self>) -> AnyElement {
        let busy = is_busy(cx);
        let providers = Store::global(cx)
            .read(cx)
            .providers
            .value
            .as_ref()
            .map(|list| list.providers.clone())
            .unwrap_or_default();
        let mut targets = Vec::new();
        for provider in providers {
            if !provider.enabled {
                continue;
            }
            for model in provider.selected_models.iter().take(4) {
                targets.push((
                    provider.id.clone(),
                    provider.display_name.clone(),
                    model.clone(),
                ));
            }
        }
        let body =
            h_flex()
                .flex_wrap()
                .gap_2()
                .px_4()
                .py_3()
                .children(targets.into_iter().take(12).map(|(pid, display, model)| {
                    let plug = plugin_id.to_owned();
                    let p_arg = pid.clone();
                    let m_arg = model.clone();
                    Button::new(SharedString::from(format!("np-probe-{pid}-{model}")))
                        .small()
                        .secondary()
                        .label(format!("{display} / {model}"))
                        .disabled(busy)
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.apply_native(
                                Change::new(
                                    t!("plugins.native_run_probe"),
                                    [
                                        "plugin",
                                        "native",
                                        "probe",
                                        &format!("--id={plug}"),
                                        &format!("--provider={p_arg}"),
                                        &format!("--model={m_arg}"),
                                        "--json",
                                    ],
                                ),
                                cx,
                            );
                        }))
                }));
        section(t!("plugins.native_run_probe"), None, body, cx).into_any_element()
    }

    fn open_native_config_dialog(
        &self,
        plugin: &NativePluginSummary,
        cfg: Option<&NativePluginConfigView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut field_inputs = Vec::new();
        for field in &plugin.manifest.settings_schema {
            let is_secret = field.kind == "secret";
            let configured = cfg.is_some_and(|c| c.configured_secrets.contains(&field.key));
            let initial = if is_secret {
                String::new()
            } else {
                cfg.and_then(|c| c.values.get(&field.key))
                    .or(field.default.as_ref())
                    .map(value_to_input_text)
                    .unwrap_or_default()
            };
            let placeholder = if is_secret && configured {
                t!("plugins.native_secret_configured").to_string()
            } else {
                field.placeholder.clone().unwrap_or_default()
            };
            let state = cx.new(|cx| {
                let mut st = InputState::new(window, cx).placeholder(placeholder);
                if !initial.is_empty() {
                    st.set_value(initial, window, cx);
                }
                st
            });
            field_inputs.push((field.clone(), state));
        }

        let view = cx.weak_entity();
        let plugin_id = plugin.id.clone();
        let title = format!("{} \u{b7} {}", plugin.name, t!("plugins.native_configure"));
        window.open_dialog(cx, move |dialog, _, cx| {
            let colors = cx.theme().colors;
            let form = v_flex()
                .gap_3()
                .children(field_inputs.iter().map(|(f, st)| {
                    v_flex()
                        .gap_1()
                        .child(div().text_sm().font_medium().child(f.label.clone()))
                        .when_some(f.description.clone(), |el, desc| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(desc),
                            )
                        })
                        .child(Input::new(st).small())
                }));
            let save_inputs = field_inputs.clone();
            let save_view = view.clone();
            let save_id = plugin_id.clone();
            let save_btn = Button::new("np-cfg-save")
                .primary()
                .small()
                .label(t!("plugins.native_save_settings"))
                .on_click(move |_, window, cx| {
                    let mut values = BTreeMap::new();
                    let mut secrets: BTreeMap<String, String> = BTreeMap::new();
                    for (field, st) in &save_inputs {
                        let raw = st.read(cx).value().trim().to_owned();
                        if field.kind == "secret" {
                            if !raw.is_empty() {
                                secrets.insert(field.key.clone(), raw);
                            }
                            continue;
                        }
                        if let Some(parsed) = parse_input_value(&field.kind, &raw) {
                            values.insert(field.key.clone(), parsed);
                        }
                    }
                    let mut args = vec![
                        "plugin".to_owned(),
                        "native".to_owned(),
                        "config".to_owned(),
                        "set".to_owned(),
                        format!("--id={save_id}"),
                        "--json".to_owned(),
                    ];
                    if !values.is_empty()
                        && let Ok(vjson) = serde_json::to_string(&values)
                    {
                        args.push(format!("--values-json={vjson}"));
                    }
                    let mut change = Change::new(t!("plugins.native_save_settings"), args);
                    if !secrets.is_empty()
                        && let Ok(sjson) = serde_json::to_string(&secrets)
                    {
                        change
                            .args
                            .push(format!("--secrets-json=@env:{NATIVE_SECRETS_ENV}"));
                        change.secrets.push(Secret {
                            variable: NATIVE_SECRETS_ENV,
                            value: sjson,
                        });
                    }
                    window.close_dialog(cx);
                    let _ = save_view.update(cx, |page, cx| page.apply_native(change, cx));
                });
            dialog.title(title.clone()).w(px(520.0)).child(
                v_flex()
                    .gap_4()
                    .child(form)
                    .child(h_flex().justify_end().child(save_btn)),
            )
        });
    }
}

fn render_native_runtime(status: &NativePluginStatus, cx: &App) -> AnyElement {
    let body = v_flex()
        .child(setting_row(
            t!("plugins.native_market_url"),
            Some(status.market_url.clone().into()),
            div(),
            cx,
        ))
        .child(row_divider(cx))
        .child(setting_row(
            t!("plugins.node_version"),
            Some(
                status
                    .node_version
                    .clone()
                    .unwrap_or_else(|| t!("plugins.node_missing").to_string())
                    .into(),
            ),
            pill(
                format!("{}", status.plugins.len()),
                cx.theme().colors.primary,
            ),
            cx,
        ));
    section(t!("plugins.native_runtime_section"), None, body, cx).into_any_element()
}

fn render_native_health(health: &[NativeHealthRecord], cx: &App) -> AnyElement {
    let colors = cx.theme().colors;
    if health.is_empty() {
        return section(
            t!("plugins.native_health_section"),
            None,
            div()
                .px_4()
                .py_3()
                .text_sm()
                .text_color(colors.muted_foreground)
                .child(t!("plugins.native_no_health")),
            cx,
        )
        .into_any_element();
    }
    let mut list = v_flex();
    for (idx, item) in health.iter().enumerate() {
        if idx > 0 {
            list = list.child(row_divider(cx));
        }
        let color = match item.status.as_str() {
            "healthy" => colors.success,
            "degraded" | "rate_limited" => colors.warning,
            _ => colors.danger,
        };
        let detail = match item.fingerprint_score {
            Some(score) => format!(
                "{} \u{b7} score {score:.0} \u{b7} {}",
                item.plugin_id, item.summary
            ),
            None => format!("{} \u{b7} {}", item.plugin_id, item.summary),
        };
        list = list.child(setting_row(
            format!("{}/{}", item.provider_id, item.model_id),
            Some(detail.into()),
            pill(item.status.clone(), color),
            cx,
        ));
    }
    section(t!("plugins.native_health_section"), None, list, cx).into_any_element()
}

fn localized_desc(en: &str, zh: Option<&str>) -> String {
    if rust_i18n::locale().starts_with("zh")
        && let Some(zh) = zh
        && !zh.is_empty()
    {
        return zh.to_owned();
    }
    en.to_owned()
}

fn runtime_badge_label(runtime: &str) -> String {
    if runtime == "declarative" {
        t!("plugins.native_pure_rust").to_string()
    } else {
        "Node.js".to_owned()
    }
}

fn value_to_input_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
}

fn parse_input_value(kind: &str, raw: &str) -> Option<serde_json::Value> {
    match kind {
        "boolean" => Some(serde_json::Value::Bool(matches!(
            raw.to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ))),
        "number" => raw
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(serde_json::Value::Number),
        "string_list" => {
            let list: Vec<serde_json::Value> = raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| serde_json::Value::String(s.to_owned()))
                .collect();
            Some(serde_json::Value::Array(list))
        }
        _ => Some(serde_json::Value::String(raw.to_owned())),
    }
}
