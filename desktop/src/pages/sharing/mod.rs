//! Sharing page: create single-use device invitations over the local gateway
//! and manage the devices that redeemed them. Only the current invitation is
//! kept in memory, and only until redemption, expiry or leaving the page.
mod picker;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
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
use crate::model::{Invitation, ShareModel, ShareSnapshot};
use crate::store::{Change, Store, query};
use crate::tr;
use crate::widgets::{page_header, pill, row_divider, section, setting_row};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_secs(5);
// Mirrors the invitation lifetime advertised by the CLI.
const INVITATION_TTL: Duration = Duration::from_secs(10 * 60);

pub struct SharingPage {
    data: ShareSnapshot,
    models: Vec<ShareModel>,
    name: Entity<InputState>,
    concurrency: Entity<InputState>,
    method: Option<String>,
    selection: picker::Selection,
    invitation: Option<Invitation>,
    expires_at: Option<Instant>,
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
        let poll = cx.spawn(async move |this, cx| {
            // Poll only while the page exists, to remove redeemed links and reflect reconnects.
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
        // Keep the invitation countdown ticking without waking the poll.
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
            method: None,
            selection: picker::Selection::default(),
            invitation: None,
            expires_at: None,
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
                            view.expires_at = None;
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
                        if let Ok(invitation) = serde_json::from_str::<Invitation>(&result) {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                invitation.link.clone(),
                            ));
                            let deadline = invitation
                                .expires_at
                                .map(|at| {
                                    let now = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|elapsed| elapsed.as_secs() as i64)
                                        .unwrap_or(0);
                                    Duration::from_secs((at - now).max(0) as u64)
                                })
                                .unwrap_or(INVITATION_TTL);
                            view.invitation = Some(invitation);
                            view.expires_at = Some(Instant::now() + deadline);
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

    fn remaining(&self) -> Option<Duration> {
        let expires = self.expires_at?;
        Some(expires.saturating_duration_since(Instant::now()))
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
                        view.expires_at = None;
                        run_change(
                            Change::new(t!("share.stop"), ["remote", "unshare", "--json"]),
                            cx,
                        );
                    });
                    true
                })
        });
    }

    fn confirm_revoke(
        &mut self,
        id: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entity = cx.entity().downgrade();
        let title = tr!("share.revoke_confirm_title", name = name);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let entity = entity.clone();
            let id = id.clone();
            dialog
                .title(title.clone())
                .description(t!("share.revoke_confirm"))
                .confirm()
                .ok_text(t!("share.revoke"))
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(t!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    let id = id.clone();
                    let _ = entity.update(cx, |view, cx| {
                        if view.invitation.as_ref().is_some_and(|inv| inv.id == id) {
                            view.invitation = None;
                            view.expires_at = None;
                        }
                        run_change(
                            Change::new(t!("share.revoke"), ["remote", "revoke", &id, "--json"]),
                            cx,
                        );
                    });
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
        let remaining = self.remaining().unwrap_or_default();
        let expired = remaining.is_zero();
        let minutes = remaining.as_secs() / 60;
        let seconds = remaining.as_secs() % 60;
        let countdown = tr!(
            "share.invitation_expires",
            time = format!("{minutes}:{seconds:02}")
        );
        let link = invitation.link.clone();
        let status = if expired {
            pill(tr!("share.invitation_expired_pill"), colors.danger)
        } else {
            pill(tr!("share.invitation_waiting"), colors.primary)
        };
        let footer: SharedString = if expired {
            tr!("share.invitation_expired")
        } else {
            tr!("share.invitation_hint")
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
                        .when(!expired, |row| {
                            row.child(
                                div()
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(countdown),
                            )
                        }),
                )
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
                                .disabled(expired)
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
            let invitation = self
                .invitation
                .as_ref()
                .filter(|inv| inv.id == id && pending);
            let status = if pending {
                pill(tr!("share.pending"), colors.warning)
            } else {
                pill(tr!("share.paired"), colors.success)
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
                        let expired = self.remaining().is_some_and(|left| left.is_zero());
                        row.child(
                            Button::new(SharedString::from(format!("copy-{id}")))
                                .secondary()
                                .small()
                                .icon(IconName::Copy)
                                .label(t!("share.copy"))
                                .disabled(expired)
                                .on_click(move |_, window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
                                    window.push_notification(
                                        Notification::success(t!("share.link_copied")),
                                        cx,
                                    );
                                }),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("revoke-{id}")))
                            .ghost()
                            .small()
                            .disabled(busy)
                            .label(t!("share.revoke"))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.confirm_revoke(id.clone(), name.clone(), window, cx);
                            })),
                    ),
                cx,
            ));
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
