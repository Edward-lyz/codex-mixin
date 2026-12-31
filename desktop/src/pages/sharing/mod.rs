//! Create device invitations over the local gateway and manage device grants.
//! Only the latest copyable short link is kept in memory while this page is open.
mod picker;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use rust_i18n::t;

use super::connection::choice_button;
use super::{is_busy, placeholder, run_change};
use crate::console::{Console, Page};
use crate::model::{Invitation, InvitationDetails, ShareModel, ShareSnapshot};
use crate::store::{Change, Store, query};
use crate::tr;
use crate::widgets::{page_header, pill, row_divider, section, setting_row};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_secs(5);
// Match the CLI defaults and limits, including when an older CLI omits invitation details.
const DEFAULT_EXPIRY_MINUTES: u32 = 10;
const DEFAULT_MAX_DEVICES: u32 = 1;
const MAX_EXPIRY_MINUTES: u32 = 365 * 24 * 60;
const MAX_DEVICES: u32 = u16::MAX as u32;

fn invite_option_picker(
    id: &'static str,
    input: &Entity<InputState>,
    presets: Vec<(u32, SharedString)>,
) -> impl IntoElement {
    let state = input.clone();
    h_flex()
        .gap_2()
        .child(div().w_24().child(Input::new(input).small()))
        .child(
            Button::new(id)
                .secondary()
                .small()
                .label(t!("share.presets"))
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, cx| {
                    let current = state.read(cx).value();
                    presets.iter().fold(menu, |menu, (preset, label)| {
                        let state = state.clone();
                        let value = preset.to_string();
                        menu.item(
                            PopupMenuItem::new(label.clone())
                                .checked(current.as_str() == value)
                                .on_click(move |_, window, cx| {
                                    state.update(cx, |state, cx| {
                                        state.set_value(value.clone(), window, cx);
                                    });
                                }),
                        )
                    })
                }),
        )
}

fn invitation_summary(details: &InvitationDetails) -> Option<SharedString> {
    let expiry = details
        .expires_at
        .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
        .map(|utc| {
            let local = utc.with_timezone(&chrono::Local);
            tr!(
                "share.invitation_expires",
                time = local.format("%Y-%m-%d %H:%M:%S")
            )
        });
    let pairings = details
        .paired_devices
        .zip(details.max_devices)
        .zip(details.remaining_devices)
        .map(|((paired, max), remaining)| {
            tr!(
                "share.invitation_pairings",
                paired = paired,
                max = max,
                remaining = remaining
            )
        });
    match (expiry, pairings) {
        (Some(expiry), Some(pairings)) => Some(format!("{expiry} \u{00b7} {pairings}").into()),
        (summary, None) | (None, summary) => summary,
    }
}

fn invitation_countdown(left: chrono::TimeDelta) -> SharedString {
    let days = left.num_days();
    let hours = left.num_hours() % 24;
    let minutes = left.num_minutes() % 60;
    let seconds = left.num_seconds() % 60;
    if days > 0 {
        let time = format!("{hours:02}:{minutes:02}:{seconds:02}");
        tr!("share.invitation_countdown_days", days = days, time = time)
    } else {
        let time = if hours > 0 {
            format!("{hours:02}:{minutes:02}:{seconds:02}")
        } else {
            format!("{minutes}:{seconds:02}")
        };
        tr!("share.invitation_countdown", time = time)
    }
}

pub struct SharingPage {
    data: ShareSnapshot,
    models: Vec<ShareModel>,
    name: Entity<InputState>,
    concurrency: Entity<InputState>,
    expires_in_minutes: Entity<InputState>,
    max_devices: Entity<InputState>,
    method: Option<String>,
    selection: picker::Selection,
    invitation: Option<Invitation>,
    loaded: bool,
    loading: bool,
    pending: bool,
    pending_models: bool,
    refreshing: bool,
    generating: bool,
    generation: u64,
    error: Option<String>,
    form_error: Option<String>,
    _poll: gpui_kit::Task<()>,
    _ticker: gpui_kit::Task<()>,
    _store: Option<Subscription>,
    _inputs: Vec<Subscription>,
}

impl SharingPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(t!("share.recipient_hint")));
        let concurrency = cx.new(|cx| InputState::new(window, cx).default_value("1"));
        let expires_in_minutes = cx.new(|cx| {
            InputState::new(window, cx).default_value(DEFAULT_EXPIRY_MINUTES.to_string())
        });
        let max_devices =
            cx.new(|cx| InputState::new(window, cx).default_value(DEFAULT_MAX_DEVICES.to_string()));
        let poll = cx.spawn(async move |this, cx| {
            // Poll while the page exists to reflect pairing and connection changes.
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                if this
                    .update(cx, |view, cx| view.refresh(false, false, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        // Update the countdown and disable copying at expiry without another CLI call.
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let active = this
                    .update(cx, |view, cx| {
                        if view.invitation.is_some() {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !active {
                    break;
                }
            }
        });
        let mut inputs = Vec::new();
        for state in [&name, &concurrency] {
            inputs.push(cx.subscribe(state, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
        }
        let mut view = Self {
            data: ShareSnapshot::default(),
            models: vec![],
            name,
            concurrency,
            expires_in_minutes,
            max_devices,
            method: None,
            selection: picker::Selection::default(),
            invitation: None,
            loaded: false,
            loading: false,
            pending: false,
            pending_models: false,
            refreshing: false,
            generating: false,
            generation: 0,
            error: None,
            form_error: None,
            _poll: poll,
            _ticker: ticker,
            _store: None,
            _inputs: inputs,
        };
        view._inputs
            .push(cx.subscribe(&view.name, |view, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    view.generate(cx);
                }
            }));
        let store = Store::global(cx);
        let subscription = cx.observe(&store, |page: &mut Self, _store, cx| {
            page.refresh(false, false, cx);
            cx.notify();
        });
        view._store = Some(subscription);
        view.refresh(true, false, cx);
        view
    }

    fn current_method(&self) -> Option<String> {
        let state = &self.data.sharing;
        if let Some(target) = &state.target {
            return Some(target.clone());
        }
        self.method
            .clone()
            .or_else(|| self.methods().first().map(|(key, _)| key.clone()))
    }

    fn refresh(&mut self, models: bool, manual: bool, cx: &mut Context<Self>) {
        if manual {
            self.refreshing = true;
            cx.notify();
        }
        if self.loading {
            // Coalesce a request that arrives while one is in flight.
            self.pending = true;
            self.pending_models |= models;
            return;
        }
        self.loading = true;
        self.generation += 1;
        let generation = self.generation;
        let request =
            query::<ShareSnapshot>(vec!["remote".into(), "devices".into(), "--json".into()], cx);
        cx.spawn(async move |this, cx| {
            let result = request.await;
            this.update(cx, |view, cx| {
                if generation != view.generation {
                    return;
                }
                view.loading = false;
                view.refreshing = false;
                match result {
                    Ok(snapshot) => {
                        view.loaded = true;
                        let still_pending = view.invitation.as_ref().is_some_and(|link| {
                            snapshot
                                .devices
                                .iter()
                                .any(|d| d.id == link.id && d.paired_at.is_none())
                        });
                        if !still_pending {
                            view.invitation = None;
                        }
                        view.data = snapshot;
                        view.error = None;
                    }
                    Err(e) => view.error = Some(e.message),
                }
                if std::mem::take(&mut view.pending) {
                    let models = std::mem::take(&mut view.pending_models);
                    view.refresh(models, false, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        if models {
            let task = query::<Vec<ShareModel>>(vec!["models".into(), "--json".into()], cx);
            cx.spawn(async move |this, cx| {
                let Ok(list) = task.await else { return };
                this.update(cx, |view, cx| {
                    view.models = list
                        .into_iter()
                        .filter(|m| {
                            m.origin
                                .as_ref()
                                .is_some_and(|o| Some(&o.provider_id) == m.owned_by.as_ref())
                        })
                        .collect();
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
    }

    fn generate(&mut self, cx: &mut Context<Self>) {
        if self.generating || !self.gateway_running(cx) || is_busy(cx) {
            return;
        }
        let Some(target) = self.current_method() else {
            return;
        };
        let Ok(concurrency) = self
            .concurrency
            .read(cx)
            .value()
            .trim()
            .parse::<std::num::NonZeroU32>()
        else {
            self.form_error = Some(t!("share.invalid_limit").to_string());
            cx.notify();
            return;
        };
        let raw = self.name.read(cx).value();
        let name = if raw.trim().is_empty() {
            t!("share.device").to_string()
        } else {
            raw.trim().to_owned()
        };
        // Keep each grant scoped even when no usage ceiling is selected.
        let state = &self.data.sharing;
        let (action, destination) = if state.target.as_ref() == Some(&target)
            || state.relay.as_ref() == Some(&target)
            || target.starts_with("lan:")
        {
            ("share", format!("--via={target}"))
        } else {
            ("invite", format!("--url={target}"))
        };
        let mut args = vec![
            "remote".to_owned(),
            action.into(),
            destination,
            format!("--name={name}"),
            format!("--max-concurrent={concurrency}"),
            "--json".into(),
        ];
        let supports_invite_options = Self::supports_invite_options(cx);
        if supports_invite_options {
            for (input, flag, default, max, invalid) in [
                (
                    &self.expires_in_minutes,
                    "--expires-in-minutes",
                    DEFAULT_EXPIRY_MINUTES,
                    MAX_EXPIRY_MINUTES,
                    "share.invalid_expiry",
                ),
                (
                    &self.max_devices,
                    "--max-devices",
                    DEFAULT_MAX_DEVICES,
                    MAX_DEVICES,
                    "share.invalid_devices",
                ),
            ] {
                let Some(value) = input
                    .read(cx)
                    .value()
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|value| (1..=max).contains(value))
                else {
                    self.form_error = Some(t!(invalid, max = max).to_string());
                    cx.notify();
                    return;
                };
                if value != default {
                    args.push(format!("{flag}={value}"));
                }
            }
        }
        if let Some(policy) = self.selection.policy() {
            args.push(format!("--limits-json={policy}"));
        }
        self.generating = true;
        self.form_error = None;
        let task = Store::global(cx).update(cx, |store, cx| {
            store.run(Change::new(t!("share.generate"), args), cx)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                view.generating = false;
                match result {
                    Ok(result) => {
                        if let Ok(mut invitation) = serde_json::from_str::<Invitation>(&result) {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                invitation.link.clone(),
                            ));
                            if !supports_invite_options {
                                invitation.details.expires_at.get_or_insert_with(|| {
                                    (chrono::Utc::now()
                                        + chrono::Duration::minutes(i64::from(
                                            DEFAULT_EXPIRY_MINUTES,
                                        )))
                                    .timestamp()
                                });
                                invitation
                                    .details
                                    .max_devices
                                    .get_or_insert(DEFAULT_MAX_DEVICES);
                                invitation.details.paired_devices.get_or_insert(0);
                                invitation
                                    .details
                                    .remaining_devices
                                    .get_or_insert(DEFAULT_MAX_DEVICES);
                            }
                            view.invitation = Some(invitation);
                            // Supersede a poll that started before the grant existed.
                            view.loading = false;
                            view.pending = false;
                            view.pending_models = false;
                            view.generation += 1;
                        } else {
                            view.form_error = Some(t!("share.invalid").to_string());
                        }
                    }
                    Err(_) => {}
                }
                view.refresh(false, false, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn methods(&self) -> Vec<(String, SharedString)> {
        let state = &self.data.sharing;
        let mut options = Vec::new();
        for url in &state.direct {
            options.push((url.clone(), tr!("share.lan", ip = url)));
        }
        for ip in &state.lan_ips {
            options.push((format!("lan:{ip}"), tr!("share.lan", ip = ip)));
        }
        if let Some(root) = &state.relay {
            options.push((root.clone(), tr!("share.community")));
        }
        options
    }

    fn gateway_running(&self, cx: &App) -> bool {
        Store::global(cx)
            .read(cx)
            .service
            .value
            .as_ref()
            .is_some_and(|s| s.is_running())
    }

    fn supports_invite_options(cx: &App) -> bool {
        Store::global(cx)
            .read(cx)
            .interface
            .value
            .as_ref()
            .is_some_and(|interface| interface.capabilities.remote_invite_options)
    }

    fn confirm_stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entity = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let entity = entity.clone();
            dialog
                .title(t!("share.stop_confirm_title"))
                .description(t!("share.stop_confirm"))
                .confirm()
                .ok_text(t!("share.stop"))
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(t!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    let _ = entity.update(cx, |view, cx| {
                        view.invitation = None;
                        run_change(
                            Change::new(t!("share.stop"), ["remote", "unshare", "--json"]),
                            cx,
                        );
                    });
                    true
                })
        });
    }

    fn confirm_revoke(id: String, device_name: Option<String>, window: &mut Window, cx: &mut App) {
        let (title, description, action) = if let Some(name) = device_name {
            (
                tr!("share.revoke_confirm_title", name = name),
                tr!("share.revoke_confirm"),
                tr!("share.revoke_device"),
            )
        } else {
            (
                tr!("share.revoke_invitation_title"),
                tr!("share.revoke_invitation_detail"),
                tr!("share.revoke_invitation"),
            )
        };
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let id = id.clone();
            let action = action.clone();
            dialog
                .title(title.clone())
                .description(description.clone())
                .confirm()
                .ok_text(action.clone())
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(t!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    run_change(
                        Change::new(action.clone(), ["remote", "revoke", &id, "--json"]),
                        cx,
                    );
                    true
                })
        });
    }

    fn render_gateway_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.gateway_running(cx) {
            return None;
        }
        let colors = cx.theme().colors;
        let busy = is_busy(cx);
        Some(
            h_flex()
                .gap_3()
                .p_4()
                .rounded_xl()
                .border_1()
                .border_color(colors.border)
                .bg(colors.group_box)
                .shadow_xs()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size_5()
                        .text_color(colors.warning),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .child(t!("share.gateway_off")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(t!("share.start")),
                        ),
                )
                .child(
                    Button::new("sharing-start-gateway")
                        .primary()
                        .small()
                        .disabled(busy)
                        .label(t!("share.start_gateway"))
                        .on_click(|_, _, cx| {
                            run_change(
                                Change::new(
                                    t!("share.start_gateway"),
                                    ["service", "start", "--managed", "--json"],
                                ),
                                cx,
                            );
                        }),
                )
                .child(
                    Button::new("sharing-open-settings")
                        .ghost()
                        .small()
                        .label(t!("share.open_settings"))
                        .on_click(|_, _, cx| Console::open(Some(Page::Settings), cx)),
                ),
        )
    }

    fn render_invitation(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let invitation = self.invitation.as_ref()?;
        let colors = cx.theme().colors;
        let details = self
            .data
            .devices
            .iter()
            .find(|device| device.id == invitation.id && device.paired_at.is_none())
            .map(|device| &device.invitation)
            .filter(|details| details.max_devices.is_some())
            .unwrap_or(&invitation.details);
        let left = details
            .expires_at
            .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
            .map(|end| end.signed_duration_since(chrono::Utc::now()));
        let expired = left.is_some_and(|left| left <= chrono::TimeDelta::zero());
        let full = details.remaining_devices == Some(0);
        let link = invitation.link.clone();
        let (status, footer) = match (expired, full) {
            (true, _) => (
                pill(tr!("share.invitation_expired_pill"), colors.danger),
                tr!("share.invitation_expired"),
            ),
            (_, true) => (
                pill(tr!("share.invitation_full_pill"), colors.warning),
                tr!("share.invitation_full"),
            ),
            _ => (
                pill(tr!("share.invitation_waiting"), colors.primary),
                tr!("share.invitation_hint"),
            ),
        };
        Some(
            v_flex()
                .gap_3()
                .p_4()
                .rounded_xl()
                .border_1()
                .border_color(colors.primary.opacity(0.4))
                .bg(colors.group_box)
                .shadow_xs()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Link2)
                                .size_4()
                                .text_color(colors.primary),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_sm()
                                .font_semibold()
                                .child(t!("share.invitation_title")),
                        )
                        .child(status)
                        .when_some(left.filter(|_| !expired && !full), |row, left| {
                            row.child(
                                div()
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(invitation_countdown(left)),
                            )
                        }),
                )
                .when_some(invitation_summary(details), |card, summary| {
                    card.child(
                        div()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .child(summary),
                    )
                })
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .px_3()
                                .py_1p5()
                                .rounded_md()
                                .bg(colors.muted)
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_xs()
                                .child(link.clone()),
                        )
                        .child(
                            Button::new("copy-invitation")
                                .primary()
                                .small()
                                .icon(IconName::Copy)
                                .label(t!("share.copy_link"))
                                .disabled(expired || full)
                                .on_click(move |_, window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
                                    window.push_notification(
                                        Notification::success(t!("share.link_copied")),
                                        cx,
                                    );
                                }),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if expired {
                            colors.danger
                        } else {
                            colors.muted_foreground
                        })
                        .child(footer),
                ),
        )
    }

    fn render_active(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let state = &self.data.sharing;
        let target = state.target.as_ref()?;
        let colors = cx.theme().colors;
        let label = self
            .methods()
            .into_iter()
            .find(|(key, _)| key == target)
            .map(|(_, label)| label)
            .unwrap_or_else(|| target.clone().into());
        let is_relay = state.relay.as_ref() == Some(target);
        let detail = if is_relay {
            tr!("share.relay_detail")
        } else if target == "local" {
            tr!("share.local_detail")
        } else {
            tr!("share.lan_detail")
        };
        let busy = is_busy(cx);
        Some(section(
            t!("share.active_title"),
            None,
            v_flex()
                .child(setting_row(
                    label,
                    None,
                    h_flex()
                        .gap_2()
                        .child(pill(
                            if state.connected {
                                tr!("share.online")
                            } else {
                                tr!("share.waiting")
                            },
                            if state.connected {
                                colors.success
                            } else {
                                colors.primary
                            },
                        ))
                        .child(
                            Button::new("stop-share")
                                .ghost()
                                .small()
                                .disabled(busy)
                                .label(t!("share.stop"))
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.confirm_stop(window, cx);
                                })),
                        ),
                    cx,
                ))
                .child(
                    div()
                        .px_4()
                        .pb_3()
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(detail),
                )
                .when(is_relay, |card| {
                    card.child(
                        div()
                            .px_4()
                            .pb_3()
                            .text_xs()
                            .text_color(colors.warning)
                            .child(t!("share.community_warning")),
                    )
                }),
            cx,
        ))
    }

    fn render_compose(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = &self.data.sharing;
        let running = self.gateway_running(cx);
        let busy = is_busy(cx);
        let choices = self.methods();
        let method = self.current_method().unwrap_or_default();
        let is_relay = state.relay.as_ref() == Some(&method);
        let detail = if is_relay {
            tr!("share.relay_detail")
        } else if method == "local" {
            tr!("share.local_detail")
        } else {
            tr!("share.lan_detail")
        };
        let menu = cx.entity().downgrade();
        let body = v_flex()
            .when(state.target.is_none(), |body| {
                body.child(setting_row(
                    t!("share.method"),
                    None,
                    choice_button(
                        "share-method",
                        Some(method.clone()),
                        None,
                        choices,
                        move |choice, cx| {
                            menu.update(cx, |view, cx| {
                                view.method = choice;
                                view.form_error = None;
                                cx.notify();
                            })
                            .ok();
                        },
                    ),
                    cx,
                ))
                .child(
                    div()
                        .px_4()
                        .pb_2()
                        .text_xs()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child(detail),
                )
                .when(is_relay, |body| {
                    body.child(
                        div()
                            .px_4()
                            .pb_2()
                            .text_xs()
                            .text_color(cx.theme().colors.warning)
                            .child(t!("share.community_warning")),
                    )
                })
                .child(row_divider(cx))
            })
            .child(setting_row(
                t!("share.models"),
                Some(tr!("share.limits")),
                Button::new("share-models")
                    .secondary()
                    .small()
                    .label(self.selection.title())
                    .icon(IconName::ChevronRight)
                    .disabled(self.models.is_empty())
                    .on_click(cx.listener(|view, _, window, cx| {
                        picker::open(view.models.clone(), &view.selection, window, cx);
                    })),
                cx,
            ))
            .children(self.selection.summaries().into_iter().map(|line| {
                div()
                    .px_4()
                    .pb_1()
                    .text_xs()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child(line)
            }))
            .child(row_divider(cx))
            .child(setting_row(
                t!("share.concurrent"),
                None,
                div().w_24().child(Input::new(&self.concurrency).small()),
                cx,
            ))
            .child(row_divider(cx))
            .when(Self::supports_invite_options(cx), |body| {
                body.child(setting_row(
                    t!("share.expiry_minutes"),
                    None,
                    invite_option_picker(
                        "share-expiry-presets",
                        &self.expires_in_minutes,
                        vec![
                            (
                                DEFAULT_EXPIRY_MINUTES,
                                tr!("time.minutes", count = DEFAULT_EXPIRY_MINUTES),
                            ),
                            (60, tr!("time.hours", count = 1)),
                            (24 * 60, tr!("share.one_day")),
                            (7 * 24 * 60, tr!("share.seven_days")),
                        ],
                    ),
                    cx,
                ))
                .child(row_divider(cx))
                .child(setting_row(
                    t!("share.max_devices"),
                    None,
                    invite_option_picker(
                        "share-devices-presets",
                        &self.max_devices,
                        [DEFAULT_MAX_DEVICES, 2, 5, 10]
                            .into_iter()
                            .map(|n| (n, n.to_string().into()))
                            .collect(),
                    ),
                    cx,
                ))
                .child(row_divider(cx))
            })
            .child(setting_row(
                t!("share.recipient"),
                None,
                h_flex()
                    .gap_2()
                    .child(div().w_40().child(Input::new(&self.name).small()))
                    .child(
                        Button::new("generate-share")
                            .primary()
                            .small()
                            .icon(IconName::Link2)
                            .label(t!("share.generate"))
                            .loading(self.generating)
                            .disabled(!running || busy || self.generating || method.is_empty())
                            .on_click(cx.listener(|view, _, _, cx| view.generate(cx))),
                    ),
                cx,
            ))
            .child(
                div()
                    .px_4()
                    .pb_3()
                    .text_xs()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child(if running {
                        tr!("share.summary")
                    } else {
                        tr!("share.start")
                    }),
            )
            .when_some(self.form_error.as_ref(), |body, error| {
                body.child(
                    div()
                        .px_4()
                        .pb_3()
                        .text_sm()
                        .text_color(cx.theme().colors.danger)
                        .child(error.clone()),
                )
            });
        section(t!("share.compose_title"), None, body, cx)
    }

    fn render_devices(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let busy = is_busy(cx);
        let mut body = v_flex();
        if self.data.devices.is_empty() {
            body = body.child(
                v_flex()
                    .items_center()
                    .gap_2()
                    .py_8()
                    .child(
                        div()
                            .size_10()
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(colors.muted)
                            .child(
                                Icon::new(IconName::Users)
                                    .size_5()
                                    .text_color(colors.muted_foreground),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(colors.muted_foreground)
                            .child(t!("share.no_devices")),
                    ),
            );
        }
        for (index, device) in self.data.devices.iter().enumerate() {
            if index > 0 {
                body = body.child(row_divider(cx));
            }
            let id = device.id.clone();
            let name = device.name.clone();
            let mut usage = Vec::new();
            if let Some(n) = device.limits.max_concurrent {
                usage.push(t!("share.parallel", n = n).to_string());
            }
            let pending = device.paired_at.is_none();
            let details = &device.invitation;
            let invitation = self
                .invitation
                .as_ref()
                .filter(|inv| inv.id == id && pending);
            let status = if pending {
                pill(tr!("share.pending"), colors.warning)
            } else {
                pill(tr!("share.paired"), colors.success)
            };
            let revoke = Button::new(SharedString::from(format!("revoke-{id}")))
                .ghost()
                .small()
                .disabled(busy);
            let revoke = if let Some(invitation_id) = device.invitation_id.clone() {
                revoke
                    .label(t!("share.revoke"))
                    .dropdown_caret(true)
                    .dropdown_menu({
                        let id = id.clone();
                        move |menu, _, _| {
                            let id = id.clone();
                            let name = name.clone();
                            let invitation_id = invitation_id.clone();
                            menu.item(PopupMenuItem::new(t!("share.revoke_device")).on_click(
                                move |_, window, cx| {
                                    Self::confirm_revoke(
                                        id.clone(),
                                        Some(name.clone()),
                                        window,
                                        cx,
                                    );
                                },
                            ))
                            .item(
                                PopupMenuItem::new(t!("share.revoke_invitation")).on_click(
                                    move |_, window, cx| {
                                        Self::confirm_revoke(
                                            invitation_id.clone(),
                                            None,
                                            window,
                                            cx,
                                        );
                                    },
                                ),
                            )
                        }
                    })
                    .into_any_element()
            } else {
                revoke
                    .label(if pending {
                        t!("share.revoke_invitation")
                    } else {
                        t!("share.revoke_device")
                    })
                    .on_click({
                        let id = id.clone();
                        move |_, window, cx| {
                            Self::confirm_revoke(
                                id.clone(),
                                (!pending).then(|| name.clone()),
                                window,
                                cx,
                            );
                        }
                    })
                    .into_any_element()
            };
            body = body.child(setting_row(
                device.name.clone(),
                None,
                h_flex()
                    .gap_2()
                    .when(!usage.is_empty(), |row| {
                        row.child(
                            div()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(usage.join(" · ")),
                        )
                    })
                    .child(status)
                    .when_some(invitation, |row, inv| {
                        let link = inv.link.clone();
                        let expired = details
                            .expires_at
                            .or(inv.details.expires_at)
                            .is_some_and(|at| at <= chrono::Utc::now().timestamp());
                        row.child(
                            Button::new(SharedString::from(format!("copy-{id}")))
                                .secondary()
                                .small()
                                .icon(IconName::Copy)
                                .label(t!("share.copy"))
                                .disabled(expired || details.remaining_devices == Some(0))
                                .on_click(move |_, window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
                                    window.push_notification(
                                        Notification::success(t!("share.link_copied")),
                                        cx,
                                    );
                                }),
                        )
                    })
                    .child(revoke),
                cx,
            ));
            if pending && let Some(summary) = invitation_summary(details) {
                body = body.child(
                    div()
                        .px_4()
                        .pb_2()
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(summary),
                );
            }
            for meter in &device.meters {
                body = body.child(picker::meter_row(meter, cx));
            }
        }
        section(
            t!("share.devices_title"),
            Some(tr!("share.devices_detail")),
            body,
            cx,
        )
    }
}

impl Render for SharingPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_page(cx)
    }
}

impl SharingPage {
    fn render_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors;
        if !self.loaded {
            let retry = Button::new("retry-sharing")
                .primary()
                .small()
                .label(t!("share.retry"))
                .on_click(cx.listener(|view, _, _, cx| view.refresh(true, true, cx)));
            return match self.error.clone() {
                Some(error) => placeholder(
                    IconName::TriangleAlert,
                    t!("share.load_failed"),
                    Some(error.into()),
                    Some(retry),
                    cx,
                )
                .into_any_element(),
                None => placeholder(IconName::LoaderCircle, t!("share.loading"), None, None, cx)
                    .into_any_element(),
            };
        }
        let state = &self.data.sharing;
        let subtitle: SharedString = if state.connected {
            tr!("share.subtitle_connected")
        } else if state.target.is_some() {
            tr!("share.subtitle_connecting")
        } else {
            tr!("share.subtitle_idle")
        };
        let status = if state.connected {
            pill(tr!("share.online"), colors.success)
        } else if state.target.is_some() {
            pill(tr!("share.waiting"), colors.primary)
        } else {
            pill(tr!("share.inactive"), colors.muted_foreground)
        };
        let header = page_header(
            IconName::Share2,
            t!("console.page.sharing"),
            Some(subtitle),
            h_flex().gap_2().child(status).child(
                Button::new("refresh-sharing")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip(t!("share.refresh"))
                    .loading(self.refreshing)
                    .disabled(self.refreshing)
                    .on_click(cx.listener(|view, _, _, cx| view.refresh(true, true, cx))),
            ),
            cx,
        );
        div()
            .id("sharing-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .mx_auto()
                    .w_full()
                    .max_w(gpui_kit::rems(52.0))
                    .px_6()
                    .pt_3()
                    .pb_6()
                    .gap_5()
                    .child(header)
                    .when_some(self.error.as_ref(), |page, error| {
                        page.child(
                            div()
                                .px_1()
                                .text_xs()
                                .text_color(colors.danger)
                                .child(error.clone()),
                        )
                    })
                    .when_some(self.render_gateway_banner(cx), |page, banner| {
                        page.child(banner)
                    })
                    .when_some(self.render_invitation(cx), |page, card| page.child(card))
                    .when_some(self.render_active(cx), |page, card| page.child(card))
                    .child(self.render_compose(cx))
                    .child(self.render_devices(cx)),
            )
            .into_any_element()
    }
}
