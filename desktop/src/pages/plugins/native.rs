//! Plugin details, manifest settings, and CLI-rendered views.

use std::collections::BTreeMap;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::skeleton::Skeleton;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use rust_i18n::t;
use serde_json::{Number, Value};

use super::{
    CardAction, PluginsPage, config_query, feedback, health_badge, installed_indicator, is_busy,
    kind_label, localized_desc, plugin_change, runtime_label,
};
use crate::cli::Secret;
use crate::console::Console;
use crate::model::{
    NativeAccountActions, NativeAccountProfiles, NativeActionResult, NativeCheckins,
    NativePluginConfigView, NativePluginSummary, NativeSettingField, NativeSettingOption,
    NativeUiView, NativeVendorCli,
};
use crate::sdui::{plugin_text, render_ui_view};
use crate::store::{Change, Snapshot, Store, cli_thread, query};
use crate::tr;
use crate::widgets::{plugin_icon_tile, row_divider, section, setting_row};

const NATIVE_SECRETS_ENV: &str = "CODEX_MIXIN_DESKTOP_PLUGIN_SECRETS";
mod accounts;

impl PluginsPage {
    pub fn open_detail(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let market = self.market_entry(id, cx).cloned();
        let page = cx.entity();
        let detail = cx.new(|cx| PluginDetail::new(page, id.to_owned(), market, window, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .centered()
                .w(px(620.0))
                .p_0()
                .close_button(false)
                .child(detail.clone())
                .footer(
                    h_flex().justify_end().w_full().px_4().py_2().child(
                        Button::new("plugin-detail-close")
                            .small()
                            .ghost()
                            .label(t!("common.close"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
        });
    }
}

impl SelectItem for NativeSettingOption {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone().into()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

enum Editor {
    Text(Entity<InputState>),
    Boolean(bool),
    Select(Entity<SelectState<SearchableVec<NativeSettingOption>>>),
    StringList(Vec<Entity<InputState>>),
}

struct SettingDraft {
    field: NativeSettingField,
    editor: Editor,
    original: Option<Value>,
}

struct PluginDetail {
    page: Entity<PluginsPage>,
    id: String,
    market: Option<crate::model::NativeMarketEntry>,
    installed_signature: Option<(String, bool, u64)>,
    config_loading: bool,
    config_error: Option<SharedString>,
    settings: Vec<SettingDraft>,
    settings_open: bool,
    view: Snapshot<NativeUiView>,
    quota: Snapshot<NativeUiView>,
    profiles: Snapshot<NativeAccountProfiles>,
    checkins: Snapshot<NativeCheckins>,
    account_actions: Snapshot<NativeAccountActions>,
    vendor_cli: Snapshot<NativeVendorCli>,
    account_purpose: Option<String>,
    checkin_time: Entity<InputState>,
    checkin_timezone: Entity<InputState>,
    action_result: Option<NativeActionResult>,
    action_inputs: BTreeMap<String, Entity<InputState>>,
    form_error: Option<SharedString>,
    probe_provider: Entity<SelectState<SearchableVec<NativeSettingOption>>>,
    probe_model: Entity<SelectState<SearchableVec<NativeSettingOption>>>,
    probe_providers: Vec<NativeSettingOption>,
    probe_models: Vec<NativeSettingOption>,
    _subscriptions: Vec<Subscription>,
}

impl PluginDetail {
    fn new(
        page: Entity<PluginsPage>,
        id: String,
        market: Option<crate::model::NativeMarketEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let probe_provider = cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true)
        });
        let probe_model = cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true)
        });
        let checkin_time = cx.new(|cx| InputState::new(window, cx).placeholder("HH:MM"));
        let checkin_timezone =
            cx.new(|cx| InputState::new(window, cx).placeholder("Asia/Shanghai"));
        let page_subscription = cx.observe_in(&page, window, |detail, _, window, cx| {
            detail.sync(window, cx);
            cx.notify();
        });
        let store_subscription =
            cx.observe_in(&Store::global(cx), window, |detail, _, window, cx| {
                detail.sync_probe_choices(window, cx);
            });
        let provider_subscription = cx.subscribe_in(
            &probe_provider,
            window,
            |detail, _, _: &SelectEvent<_>, window, cx| {
                detail.probe_model.update(cx, |state, cx| {
                    state.set_selected_index(None, window, cx);
                });
                detail.sync_probe_choices(window, cx);
                cx.notify();
            },
        );
        let model_subscription =
            cx.subscribe(&probe_model, |_, _, _: &SelectEvent<_>, cx| cx.notify());
        // The click handler is still updating PluginsPage while creating this
        // entity. Its snapshot is readable after that update has returned.
        cx.defer_in(window, |detail, window, cx| {
            detail.sync(window, cx);
            detail.sync_probe_choices(window, cx);
            cx.notify();
        });
        Self {
            page,
            id,
            market,
            installed_signature: None,
            config_loading: false,
            config_error: None,
            settings: Vec::new(),
            settings_open: false,
            view: Snapshot::default(),
            quota: Snapshot::default(),
            profiles: Snapshot::default(),
            checkins: Snapshot::default(),
            account_actions: Snapshot::default(),
            vendor_cli: Snapshot::default(),
            account_purpose: None,
            checkin_time,
            checkin_timezone,
            action_result: None,
            action_inputs: BTreeMap::new(),
            form_error: None,
            probe_provider,
            probe_model,
            probe_providers: Vec::new(),
            probe_models: Vec::new(),
            _subscriptions: vec![
                page_subscription,
                store_subscription,
                provider_subscription,
                model_subscription,
            ],
        }
    }

    fn installed<'a>(&self, cx: &'a App) -> Option<&'a NativePluginSummary> {
        self.page
            .read(cx)
            .installed()
            .iter()
            .find(|plugin| plugin.id == self.id)
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let installed = self.installed(cx).cloned();
        let signature = installed.as_ref().map(|plugin| {
            (
                plugin.version.clone(),
                plugin.enabled,
                plugin.installed_at_ms,
            )
        });
        if self.installed_signature == signature {
            return;
        }
        let version_changed = self.installed_signature.as_ref().map(|state| &state.0)
            != signature.as_ref().map(|state| &state.0);
        self.installed_signature = signature;
        if let Some(plugin) = installed {
            if version_changed {
                self.action_inputs.clear();
                for action in &plugin.manifest.ui.actions {
                    if let Some(schema) = &action.input_schema {
                        let hint = schema["properties"]
                            .as_object()
                            .into_iter()
                            .flatten()
                            .map(|(k, p)| format!("{}:{}", k, p["type"].as_str().unwrap_or("?")))
                            .collect::<Vec<_>>()
                            .join(", ");
                        self.action_inputs.insert(
                            action.id.clone(),
                            cx.new(|cx| {
                                InputState::new(window, cx).placeholder(format!("JSON: {hint}"))
                            }),
                        );
                    }
                }
                self.settings.clear();
                self.load_config(&plugin, window, cx);
            }
            self.load_views(&plugin, cx);
            self.load_accounts(&plugin, cx);
        } else {
            self.settings.clear();
            self.view = Snapshot::default();
            self.quota = Snapshot::default();
            self.profiles = Snapshot::default();
            self.checkins = Snapshot::default();
            self.account_actions = Snapshot::default();
            self.vendor_cli = Snapshot::default();
        }
    }

    fn sync_probe_choices(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(plugin) = self.installed(cx).filter(|plugin| {
            plugin
                .manifest
                .capabilities
                .probe
                .as_ref()
                .is_some_and(|probe| probe.enabled)
                || plugin
                    .manifest
                    .ui
                    .actions
                    .iter()
                    .any(|action| action.requires_target_model)
        }) else {
            return;
        };
        let managed_provider = plugin.mixin_provider_id.clone();
        let store = Store::global(cx);
        let providers = store
            .read(cx)
            .providers
            .value
            .as_ref()
            .map_or(&[][..], |list| list.providers.as_slice());
        let mut options = providers
            .iter()
            .filter(|provider| {
                provider.enabled
                    && (!provider.cached_models.is_empty() || !provider.selected_models.is_empty())
            })
            .map(|provider| NativeSettingOption {
                label: format!("{} ({})", provider.display_name, provider.id),
                value: provider.id.clone(),
            })
            .collect::<Vec<_>>();
        options.sort_by(|a, b| a.label.cmp(&b.label));
        let options_changed = self.probe_providers != options;
        let default_provider = managed_provider
            .as_ref()
            .filter(|id| options_changed && options.iter().any(|option| &option.value == *id));
        let selected = self
            .probe_provider
            .read(cx)
            .selected_value()
            .filter(|id| options.iter().any(|option| &option.value == *id))
            .or(default_provider);
        let models = providers
            .iter()
            .find(|provider| selected == Some(&provider.id))
            .map(|provider| {
                let mut models: BTreeMap<_, _> = provider
                    .selected_models
                    .iter()
                    .filter(|id| !provider.unavailable_selected_models.contains(id))
                    .map(|id| (id.clone(), id.clone()))
                    .collect();
                for model in provider.cached_models.iter() {
                    let label = model
                        .display_name
                        .as_ref()
                        .filter(|name| *name != &model.id)
                        .map_or_else(|| model.id.clone(), |name| format!("{name} ({})", model.id));
                    models.insert(model.id.clone(), label);
                }
                models
                    .into_iter()
                    .map(|(value, label)| NativeSettingOption { value, label })
                    .collect()
            })
            .unwrap_or_default();
        if options_changed {
            self.probe_providers = options.clone();
            self.probe_provider.update(cx, |state, cx| {
                state.set_items(SearchableVec::new(options), window, cx);
                if state.selected_value().is_none()
                    && let Some(provider) = default_provider
                {
                    state.set_selected_value(provider, window, cx);
                }
            });
        }
        if self.probe_models != models {
            self.probe_models = models;
            self.probe_model.update(cx, |state, cx| {
                state.set_items(SearchableVec::new(self.probe_models.clone()), window, cx);
            });
        }
        cx.notify();
    }

    fn load_config(
        &mut self,
        plugin: &NativePluginSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.config_loading || plugin.manifest.settings_schema.is_empty() {
            return;
        }
        self.config_loading = true;
        self.config_error = None;
        let fields = plugin.manifest.settings_schema.clone();
        let version = plugin.version.clone();
        let work = config_query(&self.id, cx);
        cx.spawn_in(window, async move |view, cx| {
            let result = work.await;
            let _ = cx.update(|window, cx| {
                let _ = view.update(cx, |detail, cx| {
                    detail.config_loading = false;
                    let installed = detail.installed(cx).cloned();
                    if let Some(current) = installed.as_ref()
                        && current.version != version
                    {
                        detail.load_config(current, window, cx);
                    } else if installed.is_some() {
                        match result {
                            Ok(config) => detail.set_config(fields, &config, window, cx),
                            Err(error) => detail.config_error = Some(error.message.into()),
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    fn set_config(
        &mut self,
        fields: Vec<NativeSettingField>,
        config: &NativePluginConfigView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings = fields
            .into_iter()
            .map(|field| {
                let secret = field.kind == "secret";
                let mut original = if secret {
                    None
                } else {
                    config
                        .values
                        .get(&field.key)
                        .or(field.default.as_ref())
                        .cloned()
                };
                if original.is_none() {
                    original = match field.kind.as_str() {
                        "boolean" => Some(Value::Bool(false)),
                        "string_list" => Some(Value::Array(Vec::new())),
                        _ => None,
                    };
                }
                let editor = match field.kind.as_str() {
                    "boolean" => Editor::Boolean(
                        original
                            .as_ref()
                            .and_then(Value::as_bool)
                            .unwrap_or_default(),
                    ),
                    "select" => {
                        let options: Vec<_> = field
                            .options
                            .iter()
                            .map(|option| NativeSettingOption {
                                value: option.value.clone(),
                                label: plugin_text(&option.label).to_string(),
                            })
                            .collect();
                        let selected = original
                            .as_ref()
                            .and_then(Value::as_str)
                            .and_then(|value| {
                                options.iter().position(|option| option.value == value)
                            })
                            .map(|index| IndexPath::default().row(index));
                        Editor::Select(cx.new(|cx| {
                            SelectState::new(SearchableVec::new(options), selected, window, cx)
                        }))
                    }
                    "string_list" => Editor::StringList(
                        original
                            .as_ref()
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(|value| {
                                cx.new(|cx| {
                                    let mut input = InputState::new(window, cx);
                                    input.set_value(value.to_owned(), window, cx);
                                    input
                                })
                            })
                            .collect(),
                    ),
                    _ => {
                        let placeholder =
                            if secret && config.configured_secrets.contains(&field.key) {
                                tr!("plugins.secret_configured")
                            } else {
                                plugin_text(field.placeholder.as_deref().unwrap_or_default())
                            };
                        let text = original.as_ref().map(value_to_text).unwrap_or_default();
                        Editor::Text(cx.new(|cx| {
                            let mut input = InputState::new(window, cx)
                                .masked(secret)
                                .placeholder(placeholder);
                            if !text.is_empty() {
                                input.set_value(text, window, cx);
                            }
                            input
                        }))
                    }
                };
                SettingDraft {
                    field,
                    editor,
                    original,
                }
            })
            .collect();
    }

    fn load_views(&mut self, plugin: &NativePluginSummary, cx: &mut Context<Self>) {
        self.load_view("plugin_detail", plugin, cx);
        self.load_view("quota_wall", plugin, cx);
    }

    fn load_view(
        &mut self,
        slot: &'static str,
        plugin: &NativePluginSummary,
        cx: &mut Context<Self>,
    ) {
        if !plugin.enabled
            || (!plugin.allows("auth.checkin@1")
                && plugin.unavailable_optional.contains_key("ui.view@1"))
        {
            return;
        }
        let state = if slot == "quota_wall" {
            // Declarative plugins return the same view for every slot.
            if plugin.runtime == "declarative"
                || !plugin.manifest.ui.slots.iter().any(|value| value == slot)
            {
                return;
            }
            &mut self.quota
        } else {
            &mut self.view
        };
        if !state.begin() {
            return;
        }
        let version = plugin.version.clone();
        let may_provision_node = plugin.runtime == "node_stdio"
            && !self
                .page
                .read(cx)
                .status
                .value
                .as_ref()
                .is_some_and(|status| status.node_available);
        let work = query(
            vec![
                "plugin".into(),
                "view".into(),
                format!("--id={}", self.id),
                format!("--slot={slot}"),
                format!(
                    "--locale={}",
                    if rust_i18n::locale().starts_with("zh") {
                        "zh-CN"
                    } else {
                        "en"
                    }
                ),
                "--json".into(),
            ],
            cx,
        );
        cx.spawn(async move |view, cx| {
            let result = work.await;
            let _ = view.update(cx, |detail, cx| {
                let plugin = detail.installed(cx).cloned();
                let state = if slot == "quota_wall" {
                    &mut detail.quota
                } else {
                    &mut detail.view
                };
                let retry = state.finish(result);
                if let Some(plugin) = plugin
                    && (retry || plugin.version != version)
                {
                    detail.load_view(slot, &plugin, cx);
                }
                if may_provision_node {
                    detail.page.update(cx, |page, cx| page.reload_status(cx));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn run(&self, change: Change, cx: &mut Context<Self>) {
        let id = self.id.clone();
        self.page
            .update(cx, |page, cx| page.run_change(Some(id), change, cx));
    }

    fn run_action(&mut self, change: Change, cx: &mut Context<Self>) {
        self.action_result = None;
        let id = self.id.clone();
        let work = self
            .page
            .update(cx, |page, cx| page.apply_change(Some(id), change, cx));
        if let Some(work) = work {
            cx.spawn(async move |view, cx| {
                let result = work.await;
                let _ = view.update(cx, |detail, cx| {
                    if let Ok(output) = result {
                        detail.action_result = serde_json::from_str(&output).ok();
                        if let Some(plugin) = detail.installed(cx).cloned() {
                            detail.load_views(&plugin, cx);
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut values = BTreeMap::new();
        let mut secrets = BTreeMap::new();
        self.form_error = None;
        for draft in &self.settings {
            if draft.field.kind == "secret" {
                if let Editor::Text(input) = &draft.editor {
                    let value = input.read(cx).value();
                    if !value.trim().is_empty() {
                        secrets.insert(draft.field.key.clone(), value.to_string());
                    }
                }
                continue;
            }
            let parsed = match &draft.editor {
                Editor::Boolean(value) => Some(Value::Bool(*value)),
                Editor::Select(state) => {
                    state.read(cx).selected_value().cloned().map(Value::String)
                }
                Editor::StringList(items) => Some(Value::Array(
                    items
                        .iter()
                        .map(|item| Value::String(item.read(cx).value().to_string()))
                        .collect(),
                )),
                Editor::Text(input) => {
                    let raw = input.read(cx).value();
                    match draft.field.kind.as_str() {
                        "number" if raw.trim().is_empty() => None,
                        "number" => {
                            let Ok(number) = serde_json::from_str::<Number>(raw.trim()) else {
                                self.form_error = Some(tr!(
                                    "plugins.invalid_number",
                                    field = plugin_text(&draft.field.label)
                                ));
                                cx.notify();
                                return;
                            };
                            Some(Value::Number(number))
                        }
                        _ => Some(Value::String(raw.to_string())),
                    }
                }
            };
            if parsed != draft.original
                && !(parsed.as_ref() == Some(&Value::String(String::new()))
                    && draft.original.is_none())
            {
                values.insert(draft.field.key.clone(), parsed.unwrap_or(Value::Null));
            }
        }
        if values.is_empty() && secrets.is_empty() {
            return;
        }
        let mut change = Change::new(
            t!("plugins.save_settings"),
            [
                "plugin".into(),
                "config".into(),
                "set".into(),
                format!("--id={}", self.id),
                "--json".into(),
            ],
        );
        if !values.is_empty() {
            let Ok(json) = serde_json::to_string(&values) else {
                self.form_error = Some(tr!("plugins.settings_encode_error"));
                cx.notify();
                return;
            };
            change.args.push(format!("--values-json={json}"));
        }
        if !secrets.is_empty() {
            let Ok(json) = serde_json::to_string(&secrets) else {
                self.form_error = Some(tr!("plugins.settings_encode_error"));
                cx.notify();
                return;
            };
            change
                .args
                .push(format!("--secrets-json=@env:{NATIVE_SECRETS_ENV}"));
            change.secrets.push(Secret {
                variable: NATIVE_SECRETS_ENV,
                value: json,
            });
        }
        let id = self.id.clone();
        let work = self
            .page
            .update(cx, |page, cx| page.apply_change(Some(id), change, cx));
        if let Some(work) = work {
            cx.spawn_in(window, async move |view, cx| {
                if work.await.is_ok() {
                    let _ = cx.update(|window, cx| {
                        let _ = view.update(cx, |detail, cx| {
                            if let Some(plugin) = detail.installed(cx).cloned() {
                                // Drop submitted secret drafts as soon as the CLI confirms the save.
                                detail.settings.clear();
                                detail.load_config(&plugin, window, cx);
                                detail.load_views(&plugin, cx);
                            }
                            cx.notify();
                        });
                    });
                }
            })
            .detach();
        }
    }

    fn settings_form(
        &self,
        plugin: &NativePluginSummary,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if plugin.manifest.settings_schema.is_empty() {
            return None;
        }
        let busy = is_busy(cx);
        let colors = cx.theme().colors;
        let plugin = plugin.clone();
        let body = v_flex()
            .px_4()
            .py_3()
            .gap_3()
            .when(self.config_loading && self.settings.is_empty(), |body| {
                body.child(Skeleton::new().h_8())
            })
            .when_some(self.config_error.clone(), |body, error| {
                body.child(feedback(
                    error,
                    colors.danger,
                    Some(
                        Button::new("plugin-config-retry")
                            .small()
                            .ghost()
                            .label(t!("plugins.retry"))
                            .disabled(busy)
                            .on_click(cx.listener(move |detail, _, window, cx| {
                                detail.load_config(&plugin, window, cx)
                            })),
                    ),
                ))
            })
            .children(self.settings.iter().enumerate().map(|(index, draft)| {
                let label = plugin_text(&draft.field.label);
                let control = match &draft.editor {
                    Editor::Text(input) => {
                        Input::new(input).small().disabled(busy).into_any_element()
                    }
                    Editor::Select(state) => Select::new(state)
                        .small()
                        .disabled(busy)
                        .accessibility_label(label.clone())
                        .placeholder(t!("plugins.select_value"))
                        .into_any_element(),
                    Editor::Boolean(value) => Switch::new(("plugin-setting", index))
                        .small()
                        .checked(*value)
                        .disabled(busy)
                        .on_change(cx.listener(move |detail, checked: &bool, _, cx| {
                            if let Some(draft) = detail.settings.get_mut(index) {
                                draft.editor = Editor::Boolean(*checked);
                                cx.notify();
                            }
                        }))
                        .into_any_element(),
                    Editor::StringList(items) => self
                        .string_list_editor(index, items, busy, cx)
                        .into_any_element(),
                };
                let label = if draft.field.required {
                    tr!("plugins.required_field", field = label)
                } else {
                    label
                };
                v_flex()
                    .gap_1()
                    .child(div().text_sm().font_medium().child(label))
                    .when_some(draft.field.description.as_deref(), |body, description| {
                        body.child(
                            div()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(plugin_text(description)),
                        )
                    })
                    .child(control)
            }))
            .when_some(self.form_error.clone(), |body, error| {
                body.child(feedback(error, colors.danger, None))
            })
            .when(!self.settings.is_empty(), |body| {
                body.child(
                    h_flex().justify_end().child(
                        Button::new("plugin-settings-save")
                            .small()
                            .primary()
                            .label(t!("plugins.save_settings"))
                            .disabled(busy || self.config_loading)
                            .on_click(cx.listener(|detail, _, window, cx| {
                                detail.save_settings(window, cx)
                            })),
                    ),
                )
            });
        Some(section(t!("plugins.settings"), None, body, cx).into_any_element())
    }

    fn string_list_editor(
        &self,
        field_index: usize,
        items: &[Entity<InputState>],
        busy: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .gap_1()
            .children(items.iter().enumerate().map(|(item_index, input)| {
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(input).small().disabled(busy)),
                    )
                    .child(
                        Button::new(("plugin-list-remove", input.entity_id()))
                            .small()
                            .ghost()
                            .icon(IconName::Minus)
                            .tooltip(t!("plugins.remove_item"))
                            .disabled(busy)
                            .on_click(cx.listener(move |detail, _, _, cx| {
                                if let Some(SettingDraft {
                                    editor: Editor::StringList(items),
                                    ..
                                }) = detail.settings.get_mut(field_index)
                                    && item_index < items.len()
                                {
                                    items.remove(item_index);
                                    cx.notify();
                                }
                            })),
                    )
            }))
            .child(
                h_flex().child(
                    Button::new(("plugin-list-add", field_index))
                        .small()
                        .outline()
                        .icon(IconName::Plus)
                        .label(t!("plugins.add_item"))
                        .disabled(busy)
                        .on_click(cx.listener(move |detail, _, window, cx| {
                            if let Some(SettingDraft {
                                editor: Editor::StringList(items),
                                ..
                            }) = detail.settings.get_mut(field_index)
                            {
                                items.push(cx.new(|cx| InputState::new(window, cx)));
                                cx.notify();
                            }
                        })),
                ),
            )
    }

    fn render_actions(
        &self,
        plugin: &NativePluginSummary,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy = is_busy(cx);
        let enabled = plugin.enabled;
        let name = plugin.name.clone();
        h_flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("plugin-review-update")
                    .small()
                    .ghost()
                    .label(t!("plugins.review_update"))
                    .disabled(busy || self.page.read(cx).reviewing)
                    .on_click(cx.listener(|detail, _, window, cx| {
                        let id = detail.id.clone();
                        detail.page.update(cx, |page, cx| {
                            page.review_plan(id.clone(), Some(id), true, window, cx);
                        });
                    })),
            )
            .when(!plugin.manifest.settings_schema.is_empty(), |actions| {
                actions.child(
                    Button::new("plugin-settings-disclosure")
                        .small()
                        .outline()
                        .label(t!("plugins.settings"))
                        .icon(if self.settings_open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .on_click(cx.listener(|detail, _, _, cx| {
                            detail.settings_open = !detail.settings_open;
                            cx.notify();
                        })),
                )
            })
            .when_some(plugin.mixin_provider_id.clone(), |actions, provider_id| {
                actions.child(
                    Button::new("plugin-open-provider")
                        .small()
                        .ghost()
                        .label(t!("plugins.open_provider"))
                        .on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            let provider_id = provider_id.clone();
                            cx.defer(move |cx| Console::open_provider(provider_id, cx));
                        }),
                )
            })
            .when(
                plugin.mixin_provider_id.is_some() && plugin.enabled,
                |actions| {
                    actions.child(
                        Button::new("plugin-sync")
                            .outline()
                            .small()
                            .label(t!("plugins.sync"))
                            .disabled(busy)
                            .on_click(cx.listener(|detail, _, _, cx| {
                                detail
                                    .run(plugin_change(t!("plugins.sync"), "sync", &detail.id), cx)
                            })),
                    )
                },
            )
            .child(
                Button::new("plugin-enable-state")
                    .ghost()
                    .small()
                    .label(if enabled {
                        t!("plugins.disable")
                    } else {
                        t!("plugins.enable")
                    })
                    .disabled(busy)
                    .on_click(cx.listener(move |detail, _, _, cx| {
                        let (label, command) = if enabled {
                            (t!("plugins.disable"), "disable")
                        } else {
                            (t!("plugins.enable"), "enable")
                        };
                        detail.run(plugin_change(label, command, &detail.id), cx);
                    })),
            )
            .child(
                Button::new("plugin-remove")
                    .ghost()
                    .small()
                    .label(t!("plugins.remove"))
                    .disabled(busy)
                    .on_click(cx.listener(move |detail, _, window, cx| {
                        PluginsPage::confirm_remove(
                            detail.page.downgrade(),
                            detail.id.clone(),
                            &name,
                            window,
                            cx,
                        );
                    })),
            )
    }

    fn plugin_actions(
        &self,
        plugin: &NativePluginSummary,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let busy = is_busy(cx) || !plugin.enabled;
        let action_buttons = plugin.manifest.ui.actions.iter();
        action_buttons.clone().next()?;
        let has_target_actions = action_buttons
            .clone()
            .any(|action| action.requires_target_model);
        let target_ready = self.probe_provider.read(cx).selected_value().is_some()
            && self.probe_model.read(cx).selected_value().is_some();
        let body = v_flex().when(has_target_actions, |body| body.child(self.target_controls(cx))).children(action_buttons.enumerate().map(|(index, action)| {
            let args = vec![
                "plugin".into(),
                "action".into(),
                format!("--id={}", self.id),
                format!("--action={}", action.id),
                "--json".into(),
            ];
            let label = plugin_text(&action.label);
            let dangerous = action.dangerous;
            let targeted = action.requires_target_model;
            let editor = self.action_inputs.get(&action.id).cloned();
            let input = editor.clone();
            let button = Button::new(("plugin-custom-action", index))
                .small()
                .when(dangerous, |button| button.danger())
                .when(!dangerous && action.primary, |button| button.primary())
                .label(label.clone())
                .disabled(busy || (targeted && !target_ready))
                .on_click(cx.listener(move |detail, _, window, cx| {
                    let mut args = args.clone();
                    let raw = input.as_ref().map(|field| field.read(cx).value()).unwrap_or_default();
                    let mut target_label = None;
                    if targeted {
                        let (Some(provider), Some(model)) = (
                            detail.probe_provider.read(cx).selected_value(),
                            detail.probe_model.read(cx).selected_value(),
                        ) else {
                            return;
                        };
                        let mut params = if raw.trim().is_empty() {
                            serde_json::Map::new()
                        } else if let Ok(Value::Object(values)) = serde_json::from_str(raw.trim()) {
                            values
                        } else {
                            detail.action_result = Some(NativeActionResult {
                                message: t!("plugins.action_input").into_owned(),
                                ok: false,
                                view: None,
                            });
                            cx.notify();
                            return;
                        };
                        params.insert("target".into(), serde_json::json!({ "provider_id": provider.to_string(), "model_id": model.to_string() }));
                        target_label = Some(format!("{provider} / {model}"));
                        args.push(format!("--params-json={}", Value::Object(params)));
                    } else if !raw.trim().is_empty() {
                        args.push(format!("--params-json={}", raw.trim()));
                    }
                    if dangerous {
                        args.push("--confirm".into());
                        let weak = cx.weak_entity();
                        let action_label = label.clone();
                        let args = args.clone();
                        let confirm = t!("plugins.action_confirm");
                        let description = target_label.map_or_else(|| confirm.to_string(), |target| format!("{confirm}\n{target}"));
                        window.open_alert_dialog(cx, move |dialog, _, _| {
                            let weak = weak.clone();
                            let args = args.clone();
                            let action_label = action_label.clone();
                            dialog
                                .title(action_label.clone())
                                .description(description.clone())
                                .confirm()
                                .ok_text(action_label.clone())
                                .ok_variant(ButtonVariant::Danger)
                                .cancel_text(t!("common.cancel"))
                                .on_ok(move |_, _, cx| {
                                    let _ = weak.update(cx, |detail, cx| {
                                        detail.run_action(
                                            Change::new(action_label.clone(), args.clone()),
                                            cx,
                                        )
                                    });
                                    true
                                })
                        });
                    } else {
                        detail.run_action(Change::new(label.clone(), args.clone()), cx);
                    }
                }));
            v_flex()
                .when(index > 0, |row| row.child(row_divider(cx)))
                .when_some(editor, |row, input| {
                    row.child(Input::new(&input).small().disabled(busy))
                })
                .child(setting_row(
                    plugin_text(&action.label),
                    action.description.as_deref().map(plugin_text),
                    button,
                    cx,
                ))
        }));
        Some(section(t!("plugins.actions"), None, body, cx).into_any_element())
    }

    fn render_probe(&self, show_selects: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let provider_selected = self.probe_provider.read(cx).selected_value().is_some();
        let ready = provider_selected && self.probe_model.read(cx).selected_value().is_some();
        let body = h_flex()
            .when(show_selects, |body| body.child(self.target_controls(cx)))
            .child(
                Button::new("plugin-run-probe")
                    .outline()
                    .small()
                    .label(t!("plugins.run_probe"))
                    .disabled(!ready || is_busy(cx))
                    .on_click(cx.listener(|detail, _, _, cx| {
                        let (Some(provider), Some(model)) = (
                            detail.probe_provider.read(cx).selected_value(),
                            detail.probe_model.read(cx).selected_value(),
                        ) else {
                            return;
                        };
                        detail.run_action(
                            Change::new(
                                t!("plugins.run_probe"),
                                [
                                    "plugin".into(),
                                    "probe".into(),
                                    format!("--id={}", detail.id),
                                    format!("--provider={provider}"),
                                    format!("--model={model}"),
                                    "--json".into(),
                                ],
                            ),
                            cx,
                        );
                    })),
            );
        section(t!("plugins.probe"), None, body, cx)
    }

    fn target_controls(&self, cx: &App) -> gpui_kit::Div {
        h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .child(
                div().flex_1().min_w_0().child(
                    Select::new(&self.probe_provider)
                        .placeholder(t!("plugins.probe_provider"))
                        .small()
                        .w_full()
                        .disabled(self.probe_providers.is_empty() || is_busy(cx)),
                ),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Select::new(&self.probe_model)
                        .placeholder(t!("plugins.probe_model"))
                        .small()
                        .w_full()
                        .disabled(self.probe_models.is_empty() || is_busy(cx)),
                ),
            )
    }

    fn render_health(&self, cx: &App) -> impl IntoElement {
        let page = self.page.read(cx);
        let colors = cx.theme().colors;
        let mut records: Vec<_> = page.health(&self.id).collect();
        records.sort_by_key(|record| std::cmp::Reverse(record.updated_at_ms));
        let body = if records.is_empty() {
            div()
                .px_4()
                .py_3()
                .text_sm()
                .text_color(colors.muted_foreground)
                .child(t!("plugins.no_health"))
                .into_any_element()
        } else {
            v_flex()
                .children(records.into_iter().enumerate().map(|(index, record)| {
                    let summary = record.fingerprint_score.map_or_else(
                        || record.summary.clone(),
                        |score| {
                            t!(
                                "plugins.health_score",
                                summary = record.summary,
                                score = format!("{score:.0}")
                            )
                            .into_owned()
                        },
                    );
                    v_flex()
                        .when(index > 0, |row| row.child(row_divider(cx)))
                        .child(
                            v_flex()
                                .px_4()
                                .py_2()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .justify_between()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_sm()
                                                .font_medium()
                                                .truncate()
                                                .child(format!(
                                                    "{}/{}",
                                                    record.provider_id, record.model_id
                                                )),
                                        )
                                        .child(health_badge(&record.status, cx)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(colors.muted_foreground)
                                        .child(summary),
                                ),
                        )
                }))
                .into_any_element()
        };
        section(t!("plugins.health"), None, body, cx)
    }
}

impl Render for PluginDetail {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let installed = self.installed(cx).cloned();
        let page_title = installed
            .as_ref()
            .filter(|plugin| plugin.enabled)
            .and_then(|plugin| plugin.manifest.ui.page.as_ref())
            .map(|page| page.title.clone());
        let page = self.page.read(cx);
        let market = page
            .market_entry(&self.id, cx)
            .cloned()
            .or_else(|| self.market.clone());
        let colors = cx.theme().colors;
        let name = installed
            .as_ref()
            .map(|plugin| plugin.name.as_str())
            .or_else(|| market.as_ref().map(|entry| entry.name.as_str()))
            .unwrap_or(&self.id)
            .to_owned();
        let byline = installed
            .as_ref()
            .and_then(|plugin| plugin.manifest.author.as_ref())
            .or_else(|| market.as_ref().and_then(|entry| entry.author.as_ref()))
            .map_or_else(
                || self.id.clone(),
                |author| format!("{author} \u{b7} {}", self.id),
            );
        let market_action = market.as_ref().and_then(|entry| match installed.as_ref() {
            Some(plugin)
                if crate::updater::is_newer(entry.candidate_version(), &plugin.version) =>
            {
                Some(CardAction::Update)
            }
            None if matches!(page.card_action(entry, None), CardAction::Install) => {
                Some(CardAction::Install)
            }
            _ => None,
        });
        let pending = page.running.as_ref().and_then(Option::as_deref) == Some(self.id.as_str());
        let error = page.change_error(Some(self.id.clone()), self.page.downgrade(), cx);
        let show_installed = installed.is_some() && market_action.is_none();
        let kinds: &[String] = installed
            .as_ref()
            .map(|plugin| plugin.kinds.as_slice())
            .or_else(|| market.as_ref().map(|entry| entry.kinds.as_slice()))
            .unwrap_or(&[]);
        let header = h_flex()
            .w_full()
            .px_5()
            .py_4()
            .gap_3()
            .border_b_1()
            .border_color(colors.border)
            .child(plugin_icon_tile(kinds, true, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .text_color(colors.foreground)
                            .truncate()
                            .child(name),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .truncate()
                            .child(byline),
                    ),
            )
            .when_some(market_action, |header, action| {
                header.child(
                    Button::new("plugin-detail-install")
                        .primary()
                        .small()
                        .label(if pending {
                            tr!("plugins.working")
                        } else {
                            action.label()
                        })
                        .loading(pending)
                        .disabled(is_busy(cx))
                        .on_click(cx.listener(move |detail, _, window, cx| {
                            let id = detail.id.clone();
                            detail.page.update(cx, |page, cx| {
                                page.review_plan(
                                    id.clone(),
                                    Some(id),
                                    matches!(action, CardAction::Update),
                                    window,
                                    cx,
                                );
                            });
                        })),
                )
            })
            .when(show_installed, |header| {
                header.child(installed_indicator(pending, cx))
            })
            .when_some(page_title, |header, title| {
                header.child(
                    Button::new("open-plugin-page")
                        .small()
                        .label(tr!("plugins.open_page"))
                        .tooltip(title)
                        .on_click(cx.listener(|detail, _, _, cx| {
                            let id = detail.id.clone();
                            let cli = Store::global(cx).read(cx).cli();
                            let work = cli_thread(move || cli.plugin_page_url(&id));
                            cx.spawn(async move |view, cx| {
                                let result = work.await;
                                let _ = view.update(cx, |detail, cx| match result {
                                    Ok(url) => cx.open_url(&url),
                                    Err(error) => {
                                        detail.form_error = Some(error.message.into());
                                        cx.notify();
                                    }
                                });
                            })
                            .detach();
                        })),
                )
            });
        let mut body = v_flex().w_full().gap_4().px_5().py_4();
        if let Some((en, zh, version, kinds, runtime, homepage)) = installed
            .as_ref()
            .map(|plugin| {
                (
                    plugin.description.as_str(),
                    plugin.description_zh.as_deref(),
                    plugin.version.as_str(),
                    plugin.kinds.as_slice(),
                    plugin.runtime.as_str(),
                    plugin.manifest.homepage.as_deref(),
                )
            })
            .or_else(|| {
                market.as_ref().map(|entry| {
                    (
                        entry.description.as_str(),
                        entry.description_zh.as_deref(),
                        entry.candidate_version(),
                        entry.kinds.as_slice(),
                        entry.runtime.as_str(),
                        entry.homepage.as_deref(),
                    )
                })
            })
        {
            let kind_names = kinds
                .iter()
                .map(|kind| kind_label(kind).to_string())
                .collect::<Vec<_>>();
            body = body.child(
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .line_height(px(21.0))
                            .text_color(colors.foreground.opacity(0.84))
                            .child(localized_desc(en, zh)),
                    )
                    .child(
                        h_flex()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.muted)
                            .overflow_hidden()
                            .children(
                                [
                                    (t!("plugins.version"), format!("v{version}")),
                                    (t!("plugins.runtime"), runtime_label(runtime).to_string()),
                                    (t!("plugins.type"), kind_names.join(" / ")),
                                ]
                                .into_iter()
                                .filter(|(_, value)| !value.is_empty())
                                .enumerate()
                                .map(|(index, (label, value))| {
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .px_3()
                                        .py_2()
                                        .gap_1()
                                        .when(index > 0, |fact| {
                                            fact.border_l_1().border_color(colors.border)
                                        })
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(colors.muted_foreground)
                                                .child(label),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_medium()
                                                .text_color(colors.foreground)
                                                .child(value),
                                        )
                                }),
                            ),
                    )
                    .when_some(
                        homepage.filter(|url| {
                            url.starts_with("https://") || url.starts_with("http://")
                        }),
                        |body, url| {
                            let url = url.to_owned();
                            body.child(
                                h_flex().child(
                                    Button::new("plugin-homepage")
                                        .outline()
                                        .small()
                                        .icon(IconName::ExternalLink)
                                        .label(t!("plugins.homepage"))
                                        .on_click(move |_, _, cx| cx.open_url(&url)),
                                ),
                            )
                        },
                    ),
            );
        } else if page.status.loading || page.market.loading {
            body = body.child(Skeleton::new().h_10());
        } else {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(colors.muted_foreground)
                    .child(t!("plugins.unavailable")),
            );
        }
        if let Some(error) = error {
            body = body.child(error);
        }
        if let Some(plugin) = installed {
            body = body
                .child(self.render_actions(&plugin, cx))
                .when(self.settings_open, |body| {
                    body.children(self.settings_form(&plugin, cx))
                })
                .children(self.plugin_actions(&plugin, cx))
                .children(self.account_controls(&plugin, cx))
                .when(
                    plugin.enabled
                        && plugin
                            .manifest
                            .capabilities
                            .probe
                            .as_ref()
                            .is_some_and(|probe| probe.enabled),
                    |body| {
                        body.child(
                            self.render_probe(
                                !plugin
                                    .manifest
                                    .ui
                                    .actions
                                    .iter()
                                    .any(|action| action.requires_target_model),
                                cx,
                            ),
                        )
                    },
                )
                .when_some(self.action_result.as_ref(), |body, action| {
                    body.child(feedback(
                        plugin_text(&action.message),
                        if action.ok {
                            colors.success
                        } else {
                            colors.danger
                        },
                        None,
                    ))
                    .children(action.view.as_ref().map(|view| render_ui_view(view, cx)))
                });
            if plugin.enabled
                && (plugin.allows("auth.checkin@1")
                    || !plugin.unavailable_optional.contains_key("ui.view@1"))
            {
                let view_error = self.view.error.clone().or_else(|| self.quota.error.clone());
                body = body
                    .when(self.view.loading && self.view.value.is_none(), |body| {
                        body.child(Skeleton::new().h_10())
                    })
                    .when_some(view_error, |body, error| {
                        let plugin = plugin.clone();
                        body.child(feedback(
                            plugin_text(&error),
                            colors.danger,
                            Some(
                                Button::new("plugin-view-retry")
                                    .small()
                                    .ghost()
                                    .label(t!("plugins.retry"))
                                    .disabled(self.view.loading || self.quota.loading)
                                    .on_click(cx.listener(move |detail, _, _, cx| {
                                        detail.load_views(&plugin, cx)
                                    })),
                            ),
                        ))
                    })
                    .children(
                        self.view
                            .value
                            .as_ref()
                            .map(|view| render_ui_view(view, cx)),
                    )
                    .children(self.quota.value.as_ref().map(|view| {
                        section(
                            t!("plugins.quota"),
                            None,
                            div().px_4().py_3().child(render_ui_view(view, cx)),
                            cx,
                        )
                    }));
            }
            body = body.child(self.render_health(cx));
        }
        v_flex().w_full().child(header).child(
            div()
                .id("plugin-details-scroll")
                .w_full()
                .max_h((window.viewport_size().height - px(185.0)).min(px(560.0)))
                .overflow_y_scroll()
                .child(body),
        )
    }
}

fn value_to_text(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        _ => String::new(),
    }
}
