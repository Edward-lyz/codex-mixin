//! Provider connection settings, used inline for an existing provider and
//! inside the "Add provider" dialog for a new one. Fields follow the preset
//! the CLI describes in `interface --json`; validation stays in the CLI.

mod draft;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::tr;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::{
    AnimationExt as _, App, AppContext as _, Axis, ClipboardItem, Context, Entity,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use rust_i18n::t;

use super::{is_busy, run_change, run_change_then};
use crate::cli::Secret;
use crate::model::{Provider, ProviderCatalog, ProviderPreset};
use crate::store::{Change, Store};
use crate::widgets::{help_tip, provider_logo, row_divider, section, setting_row};

const BRIDGE_OPTIONS: [&str; 2] = ["disabled", "ducx_loopback"];
const REMOTE_PRESET: &str = "remote-mixin";
const COMMUNITY_LINK_SCHEME: &str = "mixin+e2e://";
const CACHE_WARMUP_DEFAULT_INTERVAL_SECONDS: u64 = 240;
const CACHE_WARMUP_DEFAULT_MAX_DURATION_SECONDS: u64 = 1_200;

struct Inputs {
    name: Entity<InputState>,
    base_url: Entity<InputState>,
    website: Entity<InputState>,
    api_path: Entity<InputState>,
    key: Entity<InputState>,
    remote_link: Entity<InputState>,
    quota_username: Entity<InputState>,
    workspace: Entity<InputState>,
    cookie: Entity<InputState>,
    aws_access: Entity<InputState>,
    aws_secret: Entity<InputState>,
    aws_session: Entity<InputState>,
    aws_region: Entity<InputState>,
    oauth_timeout: Entity<InputState>,
    cache_warmup_interval: Entity<InputState>,
    cache_warmup_duration: Entity<InputState>,
    quota_warmup_times: Entity<InputState>,
}

pub struct ConnectionView {
    provider: Option<Provider>,
    preset: String,
    preset_scroll: ScrollHandle,
    inputs: Inputs,
    protocol: Option<String>,
    bridge: String,
    report: bool,
    device_code: bool,
    cache_warmup: bool,
    quota_warmup: bool,
    quota_warmup_model: Option<String>,
    edits: draft::Edits,
    advanced: bool,
    link_from_clipboard: bool,
    _subscriptions: Vec<Subscription>,
}

fn text(value: &Option<String>) -> String {
    value.clone().unwrap_or_default()
}

impl ConnectionView {
    pub(super) fn is_dirty(&self) -> bool {
        self.edits.is_dirty()
    }

    pub fn new(provider: Option<Provider>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let catalog = catalog(cx);
        let preset = provider
            .as_ref()
            .map(|provider| {
                provider
                    .preset_id
                    .clone()
                    .unwrap_or_else(|| "custom".to_owned())
            })
            .unwrap_or_else(|| catalog.default_preset.clone());
        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe(&Store::global(cx), |_, _, cx| cx.notify()));
        let mut input =
            |value: String, placeholder: SharedString, masked: bool, cx: &mut Context<Self>| {
                let state = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(placeholder)
                        .masked(masked)
                        .default_value(value)
                });
                subscriptions.push(cx.subscribe(&state, |view, input, event, cx| {
                    if matches!(event, InputEvent::Change) {
                        if input == view.inputs.cookie {
                            view.edits.cookie_changed();
                        } else {
                            view.edits.changed();
                        }
                        cx.notify();
                    }
                }));
                state
            };
        let saved = provider.clone().unwrap_or_default();
        let cache_warmup = saved.cache_warmup.clone().unwrap_or_default();
        let quota_warmup = saved.quota_warmup.clone().unwrap_or_default();
        let keep: SharedString = if provider.is_some() {
            t!("connection.keep_secret").into()
        } else {
            "".into()
        };
        let inputs = Inputs {
            name: input(saved.display_name.clone(), "".into(), false, cx),
            base_url: input(
                text(&saved.base_url),
                t!("connection.base_url_placeholder").into(),
                false,
                cx,
            ),
            website: input(text(&saved.website_url), "https://".into(), false, cx),
            api_path: input(
                text(&saved.api_path),
                "/v1/chat/completions".into(),
                false,
                cx,
            ),
            key: input(String::new(), keep.clone(), true, cx),
            remote_link: input(String::new(), "mixin://".into(), true, cx),
            quota_username: input(text(&saved.quota_username), "".into(), false, cx),
            workspace: input(
                text(&saved.quota_workspace_id),
                t!("connection.optional").into(),
                false,
                cx,
            ),
            cookie: input(
                String::new(),
                if saved.quota_workspace_id.is_some() {
                    keep.clone()
                } else {
                    t!("connection.optional").into()
                },
                true,
                cx,
            ),
            aws_access: input(String::new(), keep.clone(), true, cx),
            aws_secret: input(String::new(), keep.clone(), true, cx),
            aws_session: input(String::new(), t!("connection.optional").into(), true, cx),
            aws_region: input(
                saved
                    .aws_region
                    .clone()
                    .unwrap_or_else(|| catalog.default_aws_region.clone()),
                "".into(),
                false,
                cx,
            ),
            oauth_timeout: input(
                catalog.oauth_timeout_seconds.to_string(),
                "".into(),
                false,
                cx,
            ),
            cache_warmup_interval: input(
                cache_warmup
                    .interval_seconds
                    .unwrap_or(CACHE_WARMUP_DEFAULT_INTERVAL_SECONDS)
                    .to_string(),
                "".into(),
                false,
                cx,
            ),
            cache_warmup_duration: input(
                cache_warmup
                    .max_duration_seconds
                    .unwrap_or(CACHE_WARMUP_DEFAULT_MAX_DURATION_SECONDS)
                    .to_string(),
                "".into(),
                false,
                cx,
            ),
            quota_warmup_times: input(
                quota_warmup.local_times.join(", "),
                t!("connection.quota_warmup_times_placeholder").into(),
                false,
                cx,
            ),
        };
        Self {
            protocol: provider.as_ref().map(|provider| provider.protocol.clone()),
            bridge: saved
                .baidu_auth_bridge
                .clone()
                .unwrap_or_else(|| "disabled".to_owned()),
            report: saved.baidu_code_report,
            device_code: false,
            cache_warmup: cache_warmup.enabled,
            quota_warmup: quota_warmup.enabled,
            quota_warmup_model: quota_warmup.model,
            provider,
            preset,
            preset_scroll: ScrollHandle::new(),
            inputs,
            edits: draft::Edits::default(),
            advanced: false,
            link_from_clipboard: false,
            _subscriptions: subscriptions,
        }
    }

    /// A saved provider snapshot arrived; a clean form shows it.
    pub fn sync(&mut self, provider: Provider, cx: &mut Context<Self>) {
        let store = Store::global(cx).read(cx);
        // The store drains any queued post-write read before loading becomes false.
        if !store.providers.loading && store.providers.error.is_none() {
            self.edits.accept_fresh_listing();
        }
        if !self.is_dirty() {
            self.protocol = Some(provider.protocol.clone());
            self.bridge = provider
                .baidu_auth_bridge
                .clone()
                .unwrap_or_else(|| "disabled".to_owned());
            self.report = provider.baidu_code_report;
        }
        self.provider = Some(provider);
        cx.notify();
    }

    fn preset_definition(&self, cx: &App) -> Option<ProviderPreset> {
        catalog(cx)
            .presets
            .into_iter()
            .find(|preset| preset.id == self.preset)
    }

    fn value(state: &Entity<InputState>, cx: &App) -> String {
        state.read(cx).value().trim().to_owned()
    }

    fn saved_billing_workspace(&self) -> bool {
        self.edits.saved_workspace(
            self.provider
                .as_ref()
                .is_some_and(|saved| saved.quota_workspace_id.is_some()),
        )
    }

    fn ready_to_add(&self, cx: &App) -> bool {
        if self.preset == "remote-mixin" {
            !Self::value(&self.inputs.remote_link, cx).is_empty()
        } else if self.preset == "opencode-go" {
            // The CLI supplies the preset name if the user leaves it blank.
            !self.inputs.key.read(cx).value().trim().is_empty()
        } else {
            !Self::value(&self.inputs.name, cx).is_empty()
        }
    }

    /// Builds the `provider add|update` command, or `None` while the preset
    /// catalog is still loading.
    fn save_change(&self, cx: &App) -> Option<Change> {
        if self.provider.as_ref().is_some_and(Provider::is_official) {
            let mut args = vec![
                "provider".to_owned(),
                "update".to_owned(),
                self.update_provider_id()?.to_owned(),
            ];
            let name = Self::value(&self.inputs.name, cx);
            if !name.is_empty() {
                args.extend(["--display-name".to_owned(), name]);
            }
            self.append_warmup_args(&mut args, cx);
            return Some(Change::new(t!("connection.save_label"), args).applied());
        }
        self.save_provider_change(cx)
    }

    fn save_provider_change(&self, cx: &App) -> Option<Change> {
        let creating = self.provider.is_none();
        let preset = self.preset_definition(cx)?;
        let remote = preset.id == "remote-mixin";
        let mut args = vec![
            "provider".to_owned(),
            if creating { "add" } else { "update" }.to_owned(),
        ];
        let mut secrets = Vec::new();
        if creating {
            if !self.ready_to_add(cx) {
                return None;
            }
            args.extend(["--preset".to_owned(), preset.id.clone()]);
        } else if self.provider.is_some() {
            args.push(self.update_provider_id()?.to_owned());
            self.append_warmup_args(&mut args, cx);
        }
        let name = Self::value(&self.inputs.name, cx);
        if !name.is_empty() {
            args.extend(["--display-name".to_owned(), name]);
        }
        let oauth = creating && preset.auth_mode == "local_oauth";
        if !oauth && !remote {
            for (flag, state) in [
                ("--base-url", &self.inputs.base_url),
                ("--website-url", &self.inputs.website),
            ] {
                let value = Self::value(state, cx);
                if !value.is_empty() {
                    args.extend([flag.to_owned(), value]);
                }
            }
        }
        // An emptied optional field clears the saved value.
        if self
            .provider
            .as_ref()
            .is_some_and(|saved| saved.website_url.is_some())
            && Self::value(&self.inputs.website, cx).is_empty()
        {
            args.extend(["--website-url".to_owned(), String::new()]);
        }
        if preset.custom_endpoint {
            if let Some(protocol) = &self.protocol {
                args.extend(["--protocol".to_owned(), protocol.clone()]);
            }
            let api_path = Self::value(&self.inputs.api_path, cx);
            if !api_path.is_empty() {
                args.extend(["--api-path".to_owned(), api_path]);
            }
        }
        let mut secret = |flag: &str,
                          variable: &'static str,
                          state: &Entity<InputState>,
                          args: &mut Vec<String>| {
            let value = state.read(cx).value().to_string();
            if value.is_empty() {
                return;
            }
            args.extend([flag.to_owned(), format!("@env:{variable}")]);
            secrets.push(Secret { variable, value });
        };
        if remote {
            if creating {
                secret(
                    "--key",
                    "CM_REMOTE_LINK",
                    &self.inputs.remote_link,
                    &mut args,
                );
            }
        } else if preset.auth_mode == "aws_sigv4" {
            secret(
                "--aws-access-key-id",
                "CM_AWS_ID",
                &self.inputs.aws_access,
                &mut args,
            );
            secret(
                "--aws-secret-access-key",
                "CM_AWS_SECRET",
                &self.inputs.aws_secret,
                &mut args,
            );
            secret(
                "--aws-session-token",
                "CM_AWS_SESSION",
                &self.inputs.aws_session,
                &mut args,
            );
            args.extend([
                "--aws-region".to_owned(),
                Self::value(&self.inputs.aws_region, cx),
            ]);
        } else if !oauth {
            secret("--key", "CM_API_KEY", &self.inputs.key, &mut args);
        }
        let uses_browser_oauth = creating
            && (oauth || (preset.browser_oauth && self.inputs.key.read(cx).value().is_empty()));
        if uses_browser_oauth {
            let timeout = Self::value(&self.inputs.oauth_timeout, cx);
            if !timeout.is_empty() {
                args.extend(["--oauth-timeout-seconds".to_owned(), timeout]);
            }
        }
        if creating && preset.id == "openai" && self.device_code {
            args.push("--device-code".to_owned());
        }
        if preset.quota_username_required {
            let username = Self::value(&self.inputs.quota_username, cx);
            if !username.is_empty() {
                args.extend(["--quota-username".to_owned(), username]);
            }
            args.extend(["--baidu-auth-bridge".to_owned(), self.bridge.clone()]);
            args.extend(["--baidu-code-report".to_owned(), self.report.to_string()]);
        }
        if preset.quota_credentials_required || preset.id == "opencode-go" {
            draft::billing_args(
                &mut args,
                self.saved_billing_workspace(),
                Self::value(&self.inputs.workspace, cx),
                |args| {
                    secret(
                        "--quota-auth-cookie",
                        "CM_QUOTA_COOKIE",
                        &self.inputs.cookie,
                        args,
                    )
                },
            );
        }
        let label = if creating {
            t!("connection.add_label")
        } else {
            t!("connection.save_label")
        };
        let mut change = Change::new(label, args).applied();
        change.secrets = secrets;
        Some(change)
    }

    fn update_provider_id(&self) -> Option<&str> {
        let provider = self.provider.as_ref()?;
        Some(
            provider
                .instance_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .unwrap_or(&provider.id),
        )
    }

    fn supports_quota_warmup(&self) -> bool {
        self.provider.as_ref().is_some_and(|provider| {
            matches!(
                provider.preset.as_deref().or(provider.preset_id.as_deref()),
                Some("openai" | "agy" | "antigravity")
            )
        })
    }

    fn append_warmup_args(&self, args: &mut Vec<String>, cx: &App) {
        args.extend(["--cache-warmup".to_owned(), self.cache_warmup.to_string()]);
        let interval = Self::value(&self.inputs.cache_warmup_interval, cx);
        if !interval.is_empty() {
            args.extend(["--cache-warmup-interval-seconds".to_owned(), interval]);
        }
        let duration = Self::value(&self.inputs.cache_warmup_duration, cx);
        if !duration.is_empty() {
            args.extend(["--cache-warmup-max-duration-seconds".to_owned(), duration]);
        }
        if !self.supports_quota_warmup() {
            return;
        }
        args.extend(["--quota-warmup".to_owned(), self.quota_warmup.to_string()]);
        let times = Self::value(&self.inputs.quota_warmup_times, cx)
            .split(',')
            .map(str::trim)
            .filter(|time| !time.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        if times.is_empty() {
            args.push("--clear-quota-warmup-times".to_owned());
        } else {
            args.extend(["--quota-warmup-times".to_owned(), times]);
        }
        if let Some(model) = &self.quota_warmup_model {
            args.extend(["--quota-warmup-model".to_owned(), model.clone()]);
        } else {
            args.push("--clear-quota-warmup-model".to_owned());
        }
    }

    /// Saves the form; the draft stays dirty until the CLI confirms it, so a
    /// failed save keeps the user's input. Resolves to whether it succeeded.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui_kit::Task<bool> {
        if is_busy(cx) {
            return gpui_kit::Task::ready(false);
        }
        let Some(change) = self.save_change(cx) else {
            return gpui_kit::Task::ready(false);
        };
        if self.provider.is_none() && self.preset == REMOTE_PRESET {
            // A link pasted by hand may still be on the clipboard afterwards.
            crate::invitation::mark_handled(&Self::value(&self.inputs.remote_link, cx), cx);
        }
        let submitted = self.edits.revision();
        let has_workspace = !Self::value(&self.inputs.workspace, cx).is_empty();
        let go_workspace = (self.preset == "opencode-go").then_some(has_workspace);
        let saved = run_change_then(change, cx);
        cx.spawn_in(window, async move |view, cx| {
            let ok = saved.await;
            let _ = cx.update(|window, cx| {
                let _ = view.update(cx, |view, cx| {
                    let reset_cookie = |keep_new_text: bool| {
                        view.inputs.cookie.update(cx, |input, cx| {
                            // set_value clears undo/redo without emitting another Change.
                            if keep_new_text {
                                let selection = input.selected_range();
                                let reversed = input.cursor() == selection.start;
                                input.set_value(input.value(), window, cx);
                                input.set_selected_range_with_direction(selection, reversed, cx);
                            } else {
                                input.set_value("", window, cx);
                            }
                            let hint = if has_workspace {
                                tr!("connection.keep_secret")
                            } else {
                                tr!("connection.optional")
                            };
                            input.set_placeholder(hint, window, cx);
                        });
                    };
                    view.edits
                        .finish_save(submitted, ok, go_workspace, reset_cookie);
                    cx.notify();
                });
            });
            ok
        })
    }

    pub fn set_preset(&mut self, preset: String, cx: &mut Context<Self>) {
        if self.preset == preset {
            return;
        }
        self.preset = preset;
        self.protocol = None;
        self.device_code = false;
        cx.notify();
    }
}

pub fn catalog(cx: &App) -> ProviderCatalog {
    Store::global(cx)
        .read(cx)
        .interface
        .value
        .as_ref()
        .map(|interface| interface.provider_catalog.clone())
        .unwrap_or_default()
}

fn field(label: impl Into<SharedString>, state: &Entity<InputState>) -> Field {
    Field::new()
        .label(label.into())
        .child(Input::new(state).small())
}

/// A dropdown that picks one of `options`, where `None` means "not set".
pub(super) fn choice_button(
    id: &'static str,
    current: Option<String>,
    none_label: Option<SharedString>,
    options: Vec<(String, SharedString)>,
    on_pick: impl Fn(Option<String>, &mut App) + 'static,
) -> impl IntoElement {
    let label = current
        .as_ref()
        .and_then(|value| {
            options
                .iter()
                .find(|(id, _)| id == value)
                .map(|(_, label)| label.clone())
        })
        .or_else(|| current.clone().map(SharedString::from))
        .or_else(|| none_label.clone())
        .unwrap_or_default();
    let on_pick = std::rc::Rc::new(on_pick);
    Button::new(id)
        .secondary()
        .small()
        .label(label)
        .dropdown_caret(true)
        .dropdown_menu(move |menu, _, _| {
            let mut menu = menu;
            if let Some(none_label) = &none_label {
                let on_pick = on_pick.clone();
                menu = menu.item(
                    PopupMenuItem::new(none_label.clone())
                        .checked(current.is_none())
                        .on_click(move |_, _, cx| on_pick(None, cx)),
                );
            }
            options.iter().fold(menu, |menu, (value, label)| {
                let on_pick = on_pick.clone();
                let value = value.clone();
                menu.item(
                    PopupMenuItem::new(label.clone())
                        .checked(current.as_deref() == Some(value.as_str()))
                        .on_click(move |_, _, cx| on_pick(Some(value.clone()), cx)),
                )
            })
        })
}

impl ConnectionView {
    fn render_preset_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let presets = catalog(cx).presets;
        let rows = presets
            .into_iter()
            .filter(|p| !p.existing_only)
            .map(|preset| {
                let selected = preset.id == self.preset;
                let id = preset.id.clone();
                h_flex()
                    .id(SharedString::from(format!("preset-{}", preset.id)))
                    .gap_2()
                    .h_11()
                    .px_2()
                    .flex_none()
                    .rounded(cx.theme().radius)
                    .cursor_pointer()
                    .when(selected, |row| row.bg(colors.list_active))
                    .when(!selected, |row| {
                        row.hover(|style| style.bg(colors.list_hover))
                    })
                    .on_click(cx.listener(move |view, _, _, cx| view.set_preset(id.clone(), cx)))
                    .child(provider_logo(&preset.icon, false, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_medium()
                            .child(preset.display_name),
                    )
                    .when(selected, |row| {
                        row.child(
                            Icon::new(IconName::Check)
                                .xsmall()
                                .text_color(colors.primary),
                        )
                    })
            });
        v_flex()
            .w(px(232.0))
            .h_full()
            .flex_none()
            .p_2()
            .gap_2()
            .border_r_1()
            .border_color(colors.border)
            .child(
                div()
                    .px_2()
                    .pt_1()
                    .text_sm()
                    .font_semibold()
                    .child(t!("connection.presets")),
            )
            .child(
                v_flex()
                    .id("preset-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.preset_scroll)
                    .gap_1()
                    .children(rows),
            )
    }

    fn render_fields(&self, preset: &ProviderPreset, cx: &mut Context<Self>) -> Form {
        let creating = self.provider.is_none();
        let remote = preset.id == "remote-mixin";
        let advanced = !creating || self.advanced;
        let oauth = creating && preset.auth_mode == "local_oauth";
        let interactive_oauth = creating && (oauth || preset.browser_oauth);
        let aws = preset.auth_mode == "aws_sigv4";
        let entity = cx.entity().downgrade();
        let key_label: SharedString = if preset.id == "claude-code" {
            t!("connection.key_claude_code_setup_token").into()
        } else if preset.api_key_required {
            "API Key".into()
        } else if preset.auth_mode == "local_session" {
            t!("connection.key_local_session").into()
        } else {
            t!("connection.key_optional").into()
        };
        let protocols: Vec<(String, SharedString)> = catalog(cx)
            .protocols
            .into_iter()
            .map(|protocol| (protocol.id.clone(), protocol.display_name.clone().into()))
            .collect();
        let protocol_view = entity.clone();
        let bridge_view = entity.clone();
        let report_view = entity.clone();
        let device_code_view = entity.clone();
        let oauth_hint: SharedString =
            if preset.id == "copilot" || (preset.id == "openai" && self.device_code) {
                t!("connection.device_code_hint").into()
            } else if preset.id == "claude-code" {
                t!("connection.claude_oauth_hint").into()
            } else {
                t!("connection.oauth_hint").into()
            };
        Form::new()
            .label_layout(Axis::Horizontal)
            .label_width(px(if creating { 124.0 } else { 150.0 }))
            .child(field(t!("connection.name"), &self.inputs.name))
            .when(remote && creating, |form| {
                form.child(
                    field(t!("connection.remote_link"), &self.inputs.remote_link).description(
                        if self.link_from_clipboard {
                            tr!("connection.remote_clipboard_hint")
                        } else {
                            tr!("connection.remote_hint")
                        },
                    ),
                )
            })
            .when(remote && !creating, |form| {
                form.child(
                    Field::new()
                        .label(tr!("connection.remote_address"))
                        .child(div().child(Self::value(&self.inputs.base_url, cx))),
                )
            })
            .when(!oauth && !remote, |form| {
                form.when(!aws, |form| form.child(field(key_label, &self.inputs.key)))
                    .child(field(t!("connection.base_url"), &self.inputs.base_url))
            })
            .when(preset.custom_endpoint, |form| {
                form.child(
                    Field::new().label(tr!("connection.protocol")).child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(choice_button(
                                "protocol",
                                self.protocol.clone(),
                                Some(t!("connection.protocol_auto").into()),
                                protocols,
                                move |protocol, cx| {
                                    protocol_view
                                        .update(cx, |view, cx| {
                                            view.protocol = protocol;
                                            view.edits.changed();
                                            cx.notify();
                                        })
                                        .ok();
                                },
                            ))
                            .child(help_tip(
                                "connection-protocol",
                                t!("connection.protocol_help").into(),
                                cx,
                            )),
                    ),
                )
            })
            .when(advanced && !oauth && !remote, |form| {
                form.child(field(t!("connection.website"), &self.inputs.website))
                    .when(preset.custom_endpoint, |form| {
                        form.child(field(t!("connection.api_path"), &self.inputs.api_path))
                    })
            })
            .when(aws, |form| {
                form.child(field("AWS Access Key ID", &self.inputs.aws_access))
                    .child(field("AWS Secret Access Key", &self.inputs.aws_secret))
                    .child(field("AWS Session Token", &self.inputs.aws_session))
                    .child(field("AWS Region", &self.inputs.aws_region))
            })
            .when(creating && preset.id == "openai", |form| {
                form.child(
                    Field::new().label_indent(true).child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Checkbox::new("device-code")
                                    .label(tr!("connection.device_code"))
                                    .checked(self.device_code)
                                    .on_change(move |checked, _, cx| {
                                        device_code_view
                                            .update(cx, |view, cx| {
                                                view.device_code = *checked;
                                                cx.notify();
                                            })
                                            .ok();
                                    }),
                            )
                            .child(help_tip(
                                "connection-device-code",
                                t!("connection.device_code_detail").into(),
                                cx,
                            )),
                    ),
                )
            })
            .when(interactive_oauth, |form| {
                form.child(
                    field(t!("connection.oauth_timeout"), &self.inputs.oauth_timeout)
                        .description(oauth_hint),
                )
            })
            .when(preset.quota_username_required, |form| {
                form.child(field(
                    t!("connection.quota_username"),
                    &self.inputs.quota_username,
                ))
                .child(
                    Field::new().label(tr!("connection.bridge")).child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(choice_button(
                                "bridge",
                                Some(self.bridge.clone()),
                                None,
                                BRIDGE_OPTIONS
                                    .iter()
                                    .map(|option| {
                                        let label = if *option == "disabled" {
                                            t!("connection.bridge_disabled")
                                        } else {
                                            t!("connection.bridge_ducx")
                                        };
                                        ((*option).to_owned(), label.into())
                                    })
                                    .collect(),
                                move |bridge, cx| {
                                    bridge_view
                                        .update(cx, |view, cx| {
                                            view.bridge =
                                                bridge.unwrap_or_else(|| "disabled".to_owned());
                                            view.edits.changed();
                                            cx.notify();
                                        })
                                        .ok();
                                },
                            ))
                            .child(help_tip(
                                "connection-bridge",
                                t!("connection.bridge_help").into(),
                                cx,
                            )),
                    ),
                )
                .child(
                    Field::new().label_indent(true).child(
                        Checkbox::new("code-report")
                            .label(tr!("connection.code_report"))
                            .checked(self.report)
                            .on_change(move |checked, _, cx| {
                                report_view
                                    .update(cx, |view, cx| {
                                        view.report = *checked;
                                        view.edits.changed();
                                        cx.notify();
                                    })
                                    .ok();
                            }),
                    ),
                )
            })
            .when(
                preset.quota_credentials_required || (advanced && preset.id == "opencode-go"),
                |form| {
                    let hint = if self.saved_billing_workspace() {
                        tr!("connection.go_clear_billing")
                    } else {
                        tr!("connection.go_billing")
                    };
                    form.child(
                        field(t!("connection.go_workspace"), &self.inputs.workspace)
                            .description(hint),
                    )
                    .child(field(t!("connection.cookie"), &self.inputs.cookie))
                },
            )
    }

    fn render_cache_warmup(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let switch_view = cx.entity().downgrade();
        let body = v_flex()
            .child(setting_row(
                t!("connection.enabled"),
                Some(t!("connection.cache_warmup_enabled_detail").into()),
                Switch::new("cache-warmup")
                    .checked(self.cache_warmup)
                    .on_change(move |enabled, _, cx| {
                        switch_view
                            .update(cx, |view, cx| {
                                view.cache_warmup = *enabled;
                                view.edits.changed();
                                cx.notify();
                            })
                            .ok();
                    }),
                cx,
            ))
            .child(row_divider(cx))
            .child(
                div().p_4().child(
                    Form::new()
                        .label_layout(Axis::Horizontal)
                        .label_width(px(180.0))
                        .child(
                            field(
                                t!("connection.cache_warmup_interval"),
                                &self.inputs.cache_warmup_interval,
                            )
                            .description(tr!("connection.cache_warmup_interval_hint")),
                        )
                        .child(field(
                            t!("connection.cache_warmup_duration"),
                            &self.inputs.cache_warmup_duration,
                        )),
                ),
            );
        section(
            t!("connection.cache_warmup"),
            Some(tr!("connection.cache_warmup_detail")),
            body,
            cx,
        )
    }

    fn render_quota_warmup(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let switch_view = cx.entity().downgrade();
        let model_view = cx.entity().downgrade();
        let models: Vec<(String, SharedString)> = self
            .provider
            .as_ref()
            .map(|provider| {
                let mut ids = provider.selected_models.to_vec();
                if ids.is_empty() {
                    ids.extend(provider.cached_models.iter().map(|model| model.id.clone()));
                }
                ids.into_iter()
                    .map(|model| (model.clone(), model.into()))
                    .collect()
            })
            .unwrap_or_default();
        let body = v_flex()
            .child(setting_row(
                t!("connection.enabled"),
                Some(t!("connection.quota_warmup_enabled_detail").into()),
                Switch::new("quota-warmup")
                    .checked(self.quota_warmup)
                    .on_change(move |enabled, _, cx| {
                        switch_view
                            .update(cx, |view, cx| {
                                view.quota_warmup = *enabled;
                                view.edits.changed();
                                cx.notify();
                            })
                            .ok();
                    }),
                cx,
            ))
            .child(row_divider(cx))
            .child(
                div().p_4().child(
                    Form::new()
                        .label_layout(Axis::Horizontal)
                        .label_width(px(180.0))
                        .child(
                            field(
                                t!("connection.quota_warmup_times"),
                                &self.inputs.quota_warmup_times,
                            )
                            .description(tr!("connection.quota_warmup_times_hint")),
                        )
                        .child(
                            Field::new()
                                .label(tr!("connection.quota_warmup_model"))
                                .child(choice_button(
                                    "quota-warmup-model",
                                    self.quota_warmup_model.clone(),
                                    Some(t!("connection.quota_warmup_select_model").into()),
                                    models,
                                    move |model, cx| {
                                        model_view
                                            .update(cx, |view, cx| {
                                                view.quota_warmup_model = model;
                                                view.edits.changed();
                                                cx.notify();
                                            })
                                            .ok();
                                    },
                                )),
                        ),
                ),
            );
        section(
            t!("connection.quota_warmup"),
            Some(tr!("connection.quota_warmup_detail")),
            body,
            cx,
        )
    }
}

impl ConnectionView {
    fn render_management(
        &self,
        provider: &Provider,
        preset: Option<&ProviderPreset>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy = is_busy(cx);
        let id = provider.id.clone();
        let enabled = provider.enabled;
        let toggle_id = id.clone();
        let reauthorize = preset
            .filter(|preset| {
                preset.browser_oauth && (preset.id == "openai" || !provider.api_key_configured)
            })
            .map(|_| {
                let id = id.clone();
                Button::new("reauthorize")
                    .secondary()
                    .small()
                    .label(tr!("connection.reauthorize"))
                    .disabled(busy)
                    .on_click(move |_, _, cx| {
                        let args = ["providers", "reauthorize", id.as_str()];
                        run_change(
                            Change::new(t!("connection.reauthorize"), args).applied(),
                            cx,
                        );
                    })
            });
        let clear_flag = if provider.preset_id.as_deref() == Some("aws-bedrock") {
            "--clear-aws-credentials"
        } else {
            "--clear-key"
        };
        let clear_id = id.clone();
        let remove_id = id.clone();
        let name = provider.display_name.clone();
        let body = v_flex()
            .child(setting_row(
                t!("connection.enabled"),
                Some(t!("connection.enabled_detail").into()),
                Switch::new("provider-enabled")
                    .checked(enabled)
                    .disabled(busy)
                    .on_change(move |enable, _, cx| {
                        let command = if *enable { "enable" } else { "disable" };
                        let label = if *enable {
                            t!("connection.enable_label")
                        } else {
                            t!("connection.disable_label")
                        };
                        run_change(
                            Change::new(label, ["provider", command, toggle_id.as_str()]).applied(),
                            cx,
                        );
                    }),
                cx,
            ))
            .child(row_divider(cx))
            .child(setting_row(
                t!("connection.credentials"),
                Some(t!("connection.credentials_detail").into()),
                h_flex().gap_2().children(reauthorize).child(
                    Button::new("clear-key")
                        .secondary()
                        .small()
                        .label(tr!("connection.clear_key"))
                        .disabled(busy)
                        .on_click(move |_, _, cx| {
                            run_change(
                                Change::new(
                                    t!("connection.clear_key"),
                                    ["provider", "update", clear_id.as_str(), clear_flag],
                                )
                                .applied(),
                                cx,
                            );
                        }),
                ),
                cx,
            ))
            .child(row_divider(cx))
            .child(setting_row(
                t!("connection.remove"),
                Some(t!("connection.remove_detail").into()),
                Button::new("remove-provider")
                    .danger()
                    .small()
                    .icon(IconName::Trash)
                    .label(tr!("connection.remove"))
                    .disabled(busy)
                    .on_click(move |_, window, cx| {
                        confirm_remove_provider(&remove_id, &name, window, cx);
                    }),
                cx,
            ));
        section(t!("connection.manage"), None, body, cx)
    }

    fn render_official(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let store = Store::global(cx).read(cx);
        let ech = store
            .service
            .value
            .as_ref()
            .and_then(|status| status.official_ech.clone())
            .unwrap_or_default();
        let busy = is_busy(cx);
        let body = v_flex()
            .child(setting_row(
                t!("connection.name"),
                None,
                div().w_64().child(Input::new(&self.inputs.name).small()),
                cx,
            ))
            .child(row_divider(cx))
            .child(setting_row(
                t!("connection.official_auth"),
                Some(t!("connection.official_auth_detail").into()),
                Button::new("reauthorize-official")
                    .secondary()
                    .small()
                    .label(tr!("connection.reauthorize"))
                    .disabled(busy)
                    .on_click(|_, _, cx| {
                        run_change(
                            Change::new(
                                t!("connection.reauthorize"),
                                ["providers", "reauthorize", "official"],
                            )
                            .applied(),
                            cx,
                        );
                    }),
                cx,
            ))
            .child(row_divider(cx))
            .child(setting_row(
                t!("connection.ech"),
                Some(
                    ech.fallback_reason
                        .clone()
                        .map_or_else(|| t!("connection.ech_detail").into(), SharedString::from),
                ),
                Switch::new("official-ech")
                    .checked(ech.enabled)
                    .disabled(busy)
                    .on_change(|enable, _, cx| {
                        let command = if *enable { "enable" } else { "disable" };
                        run_change(Change::new(t!("connection.ech"), ["ech", command]), cx);
                    }),
                cx,
            ));
        section(t!("connection.official"), None, body, cx)
    }

    fn render_save_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        h_flex()
            .absolute()
            .bottom_6()
            .left_0()
            .right_0()
            .justify_center()
            .child(
                h_flex()
                    .gap_3()
                    .pl_4()
                    .pr_2()
                    .py_2()
                    .rounded_xl()
                    .bg(colors.popover)
                    .border_1()
                    .border_color(colors.border)
                    .shadow_lg()
                    .child(div().text_sm().child(t!("connection.unsaved")))
                    .child(
                        Button::new("save-connection")
                            .primary()
                            .small()
                            .label(tr!("common.apply"))
                            .loading(is_busy(cx))
                            .disabled(is_busy(cx))
                            .on_click(
                                cx.listener(|view, _, window, cx| view.save(window, cx).detach()),
                            ),
                    ),
            )
            .with_animation(
                "connection-save-bar",
                gpui_kit::Animation::new(crate::theme::MOVE_DURATION)
                    .with_easing(crate::theme::curve(crate::theme::MOVE_CURVE)),
                |bar, progress| bar.opacity(progress).mb(px(-16.0 * (1.0 - progress))),
            )
    }
}

impl Render for ConnectionView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let preset = self.preset_definition(cx);
        let creating = self.provider.is_none();
        let official = self.provider.as_ref().is_some_and(Provider::is_official);
        if creating {
            let colors = cx.theme().colors;
            let advanced = self.advanced;
            return h_flex()
                .h_full()
                .w_full()
                .items_start()
                .gap_4()
                .child(self.render_preset_picker(cx))
                .when_some(preset, |layout, preset| {
                    let show_advanced =
                        preset.auth_mode != "local_oauth" && preset.id != "remote-mixin";
                    let busy = Store::global(cx).read(cx).busy();
                    layout.child(
                        v_flex()
                            .id("new-provider-fields")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_y_scroll()
                            .gap_4()
                            .p_3()
                            .rounded_lg()
                            .border_1()
                            .border_color(colors.border)
                            .child(
                                h_flex()
                                    .gap_3()
                                    .items_start()
                                    .child(provider_logo(&preset.icon, true, cx))
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_base()
                                                    .font_semibold()
                                                    .child(preset.display_name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(colors.muted_foreground)
                                                    .child(preset.description.clone()),
                                            ),
                                    ),
                            )
                            .child(row_divider(cx))
                            .when_some(busy, |pane, (label, detail)| {
                                let copy_text = detail.clone().unwrap_or_else(|| label.clone());
                                pane.child(
                                    v_flex()
                                        .w_full()
                                        .gap_1()
                                        .p_2()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(colors.border)
                                        .bg(colors.secondary)
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .justify_between()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_medium()
                                                        .text_color(colors.foreground)
                                                        .child(label),
                                                )
                                                .when(detail.is_some(), |row| {
                                                    row.child(
                                                        Button::new("copy-add-progress")
                                                            .ghost()
                                                            .xsmall()
                                                            .icon(IconName::Copy)
                                                            .on_click(move |_, _, cx| {
                                                                cx.write_to_clipboard(
                                                                    ClipboardItem::new_string(
                                                                        copy_text.to_string(),
                                                                    ),
                                                                );
                                                            }),
                                                    )
                                                }),
                                        )
                                        .when_some(detail, |card, text| {
                                            card.child(
                                                div()
                                                    .w_full()
                                                    .text_xs()
                                                    .text_color(colors.muted_foreground)
                                                    .child(text),
                                            )
                                        }),
                                )
                            })
                            .child(self.render_fields(&preset, cx))
                            .when(show_advanced, |pane| {
                                pane.child(
                                    Button::new("provider-advanced")
                                        .ghost()
                                        .small()
                                        .icon(if advanced {
                                            IconName::ChevronUp
                                        } else {
                                            IconName::ChevronDown
                                        })
                                        .label(tr!("connection.advanced"))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.advanced = !view.advanced;
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                })
                .into_any_element();
        }
        let mut body = v_flex().gap_6().w_full().max_w(gpui_kit::rems(46.0));
        if official {
            body = body.child(self.render_official(cx));
        } else if let Some(preset) = &preset {
            let form = self.render_fields(preset, cx);
            body = body.child(section(
                t!("connection.settings"),
                Some(tr!("connection.edit_hint")),
                div().p_4().child(form),
                cx,
            ));
        }
        if self.provider.is_some() {
            body = body.child(self.render_cache_warmup(cx));
        }
        if self.supports_quota_warmup() {
            body = body.child(self.render_quota_warmup(cx));
        }
        if let Some(provider) = self
            .provider
            .clone()
            .filter(|provider| !provider.is_official())
        {
            body = body.child(self.render_management(&provider, preset.as_ref(), cx));
        }
        let content = div()
            .id("connection-scroll")
            .size_full()
            .overflow_y_scroll()
            .px_6()
            .pt_2()
            .pb_24()
            .child(body);
        div()
            .relative()
            .size_full()
            .child(content)
            .when(self.is_dirty(), |view| view.child(self.render_save_bar(cx)))
            .into_any_element()
    }
}

pub(super) fn confirm_remove_provider(id: &str, name: &str, window: &mut Window, cx: &mut App) {
    let id = id.to_owned();
    let title = tr!("connection.remove_title", name = name);
    window.open_alert_dialog(cx, move |dialog, _, _| {
        let id = id.clone();
        dialog
            .title(title.clone())
            .description(tr!("connection.remove_confirm"))
            .confirm()
            .ok_text(t!("connection.remove"))
            .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
            .cancel_text(t!("common.cancel"))
            .on_ok(move |_, _, cx| {
                run_change(
                    Change::new(
                        t!("connection.remove_label"),
                        ["provider", "remove", id.as_str()],
                    )
                    .applied(),
                    cx,
                );
                true
            })
    });
}

/// A shortcut starts on its preset; the list's add button uses the CLI default.
pub(super) fn open_add_provider(preset: Option<String>, window: &mut Window, cx: &mut App) {
    open_add_dialog(preset, None, window, cx);
}

/// Fills in a link found on the clipboard. Pairing spends a device slot and
/// routes requests through the sharer, so the user still confirms it.
pub fn open_pairing_link(link: String, window: &mut Window, cx: &mut App) {
    open_add_dialog(Some(REMOTE_PRESET.to_owned()), Some(link), window, cx);
}

fn open_add_dialog(
    preset: Option<String>,
    link: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx.new(|cx| {
        let mut view = ConnectionView::new(None, window, cx);
        if let Some(preset) = preset {
            view.set_preset(preset, cx);
        }
        if let Some(link) = link {
            view.link_from_clipboard = true;
            view.inputs
                .remote_link
                .update(cx, |input, cx| input.set_value(link, window, cx));
        }
        // Reveal the shortcut once, without overriding manual scrolling on rerender.
        if let Some(api) = &Store::global(cx).read(cx).interface.value
            && let Some(index) = api
                .provider_catalog
                .presets
                .iter()
                .filter(|p| !p.existing_only)
                .position(|p| p.id == view.preset)
        {
            view.preset_scroll.scroll_to_item(index);
        }
        view
    });
    let dialog_open = Arc::new(AtomicBool::new(true));
    let submitting = Arc::new(AtomicBool::new(false));
    window.open_dialog(cx, move |dialog, _, cx| {
        let save_view = view.clone();
        let in_flight = submitting.load(Ordering::Acquire);
        let ready = view.read(cx).preset_definition(cx).is_some()
            && view.read(cx).ready_to_add(cx)
            && !is_busy(cx)
            && !in_flight;
        let close_open = dialog_open.clone();
        let cancel_open = dialog_open.clone();
        let save_open = dialog_open.clone();
        let save_submitting = submitting.clone();
        let submit = move |window: &mut Window, cx: &mut App| {
            if !save_open.load(Ordering::Acquire) || save_submitting.swap(true, Ordering::AcqRel) {
                return;
            }
            // The dialog stays open on failure so nothing typed is lost.
            let saved = save_view.update(cx, |view, cx| view.save(window, cx));
            let open = save_open.clone();
            let submitting = save_submitting.clone();
            window
                .spawn(cx, async move |cx| {
                    let ok = saved.await;
                    submitting.store(false, Ordering::Release);
                    if ok && open.load(Ordering::Acquire) {
                        open.store(false, Ordering::Release);
                        cx.update(|window, cx| window.close_dialog(cx)).ok();
                    } else {
                        cx.update(|window, _| window.refresh()).ok();
                    }
                })
                .detach();
        };
        let check_view = view.clone();
        dialog
            .title(SharedString::from(t!("connection.add_title")))
            .close_button(!in_flight)
            .overlay_closable(!in_flight)
            .keyboard(!in_flight)
            .on_close(move |_, _, _| {
                close_open.store(false, Ordering::Release);
            })
            .w(px(730.0))
            .child(div().h(px(370.0)).child(view.clone()))
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-add-provider")
                            .ghost()
                            .disabled(in_flight)
                            .label(tr!("common.cancel"))
                            .on_click(move |_, window, cx| {
                                cancel_open.store(false, Ordering::Release);
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("confirm-add-provider")
                            .primary()
                            .disabled(!ready)
                            .icon(IconName::Plus)
                            .label(tr!("connection.add_confirm"))
                            .on_click(move |_, window, cx| {
                                let draft = check_view.read(cx);
                                if draft.preset != "remote-mixin"
                                    || !ConnectionView::value(&draft.inputs.remote_link, cx)
                                        .starts_with(COMMUNITY_LINK_SCHEME)
                                {
                                    submit(window, cx);
                                    return;
                                }
                                let submit = submit.clone();
                                window.open_alert_dialog(cx, move |dialog, _, _| {
                                    let submit = submit.clone();
                                    dialog
                                        .title(tr!("share.community"))
                                        .description(tr!("share.community_warning"))
                                        .confirm()
                                        .ok_text(tr!("share.community_continue"))
                                        .cancel_text(tr!("common.cancel"))
                                        .on_ok(move |_, window, cx| {
                                            submit(window, cx);
                                            true
                                        })
                                });
                            }),
                    ),
            )
    });
}
