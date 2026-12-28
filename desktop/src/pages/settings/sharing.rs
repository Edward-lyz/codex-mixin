//! Desktop controls for the CLI's device grants. Only the current invitation
//! is kept in memory, and only until redemption, expiry or leaving Settings.
use super::*;
use crate::model::{Invitation, ShareModel, ShareSnapshot};
use crate::pages::connection::choice_button;
use gpui_kit::component::input::{Input, InputState};
use std::time::Duration;

pub(super) struct SharePanel {
    data: ShareSnapshot,
    models: Vec<(String, SharedString)>,
    name: Entity<InputState>,
    concurrency: Entity<InputState>,
    budget: Entity<InputState>,
    unit: String,
    period: String,
    method: Option<String>,
    model: Option<String>,
    invitation: Option<Invitation>,
    loading: bool,
    generation: u64,
    error: Option<String>,
    _poll: gpui_kit::Task<()>,
}

impl SharePanel {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(t!("share.recipient_hint")));
        let concurrency = cx.new(|cx| InputState::new(window, cx).default_value("1"));
        let budget = cx.new(|cx| InputState::new(window, cx).placeholder(t!("share.unlimited")));
        let poll = cx.spawn(async move |this, cx| {
            // Poll only while Settings exists, to remove redeemed links and reflect reconnects.
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                if this.update(cx, |view, cx| view.refresh(false, cx)).is_err() {
                    break;
                }
            }
        });
        let mut view = Self {
            data: ShareSnapshot::default(),
            models: vec![],
            name,
            concurrency,
            budget,
            unit: "requests".into(),
            period: "day".into(),
            method: None,
            model: None,
            invitation: None,
            loading: false,
            generation: 0,
            error: None,
            _poll: poll,
        };
        view.refresh(true, cx);
        view
    }

    pub(super) fn refresh(&mut self, models: bool, cx: &mut Context<Self>) {
        if self.loading {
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
                match result {
                    Ok(snapshot) => {
                        view.invitation = view.invitation.take().filter(|link| {
                            snapshot
                                .devices
                                .iter()
                                .any(|d| d.id == link.id && d.paired_at.is_none())
                        });
                        if view.data.sharing.target != snapshot.sharing.target {
                            view.method = snapshot.sharing.target.clone();
                        }
                        view.data = snapshot;
                        view.error = None;
                    }
                    Err(e) => view.error = Some(e.message),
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
                        .map(|m| (m.id.clone(), m.id.into()))
                        .collect();
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
    }

    fn generate(&mut self, method: String, cx: &mut Context<Self>) {
        let target = method;
        let Ok(concurrency) = self
            .concurrency
            .read(cx)
            .value()
            .trim()
            .parse::<std::num::NonZeroU32>()
        else {
            self.error = Some(t!("share.invalid_limit").to_string());
            cx.notify();
            return;
        };
        let budget = self.budget.read(cx).value();
        let total = if budget.trim().is_empty() {
            None
        } else if let Ok(limit) = budget.trim().parse::<std::num::NonZeroU64>() {
            Some(limit)
        } else {
            self.error = Some(t!("share.invalid_limit").to_string());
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
        let (action, destination) = if self.data.sharing.direct.contains(&target) {
            ("invite", format!("--url={target}"))
        } else {
            ("share", format!("--via={target}"))
        };
        let mut args = vec![
            "remote".to_owned(),
            action.into(),
            destination,
            format!("--name={name}"),
            format!("--max-concurrent={concurrency}"),
            "--json".into(),
        ];
        if let Some(total) = total {
            let policy = serde_json::json!({"budgets":[{"source":"custom","period":self.period,
                "unit":self.unit,"total":total,"percent":100}]});
            args.push(format!("--limits-json={policy}"));
        }
        if let Some(model) = &self.model {
            args.push(format!("--model={model}"));
        }
        let task = Store::global(cx).update(cx, |store, cx| {
            store.run(Change::new(t!("share.generate"), args), cx)
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = task.await else { return };
            this.update(cx, |view, cx| {
                if let Ok(invitation) = serde_json::from_str::<Invitation>(&result) {
                    cx.write_to_clipboard(ClipboardItem::new_string(invitation.link.clone()));
                    view.invitation = Some(invitation);
                    // Supersede a poll that started before the grant existed.
                    view.loading = false;
                } else {
                    view.error = Some(t!("share.invalid").to_string());
                }
                view.refresh(false, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn methods(&self) -> Vec<(String, SharedString)> {
        let state = &self.data.sharing;
        let mut options = Vec::new();
        if let Some(root) = &state.relay {
            options.push((root.clone(), tr!("share.community")));
        }
        for url in &state.direct {
            options.push((url.clone(), url.clone().into()));
        }
        for ip in &state.lan_ips {
            options.push((format!("lan:{ip}"), tr!("share.lan", ip = ip)));
        }
        options
    }
}

impl Render for SharePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = &self.data.sharing;
        let running = Store::global(cx)
            .read(cx)
            .service
            .value
            .as_ref()
            .is_some_and(|s| s.is_running());
        let busy = is_busy(cx);
        let choices = self.methods();
        let method = state
            .target
            .clone()
            .or_else(|| self.method.clone())
            .unwrap_or_else(|| choices.first().map(|v| v.0.clone()).unwrap_or_default());
        let label = choices
            .iter()
            .find(|(key, _)| key == &method)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| method.clone().into());
        let detail = if method == "local" {
            tr!("share.local_detail")
        } else if method.starts_with("lan:") || state.direct.contains(&method) {
            tr!("share.lan_detail")
        } else {
            tr!("share.relay_detail")
        };
        let menu = cx.entity().downgrade();
        let models = cx.entity().downgrade();
        let mut body = v_flex().child(setting_row(
            t!("share.method"),
            None,
            h_flex()
                .gap_2()
                .when(state.target.is_none(), |row| {
                    row.child(choice_button(
                        "share-method",
                        Some(method.clone()),
                        None,
                        choices,
                        move |choice, cx| {
                            menu.update(cx, |view, cx| {
                                view.method = choice;
                                cx.notify();
                            })
                            .ok();
                        },
                    ))
                })
                .when(state.target.is_some(), |row| {
                    row.child(div().text_sm().child(label))
                        .child(crate::widgets::pill(
                            if state.connected {
                                tr!("share.online")
                            } else {
                                tr!("share.waiting")
                            },
                            cx.theme().colors.primary,
                        ))
                })
                .child(
                    Button::new("refresh-sharing")
                        .ghost()
                        .small()
                        .icon(IconName::RefreshCw)
                        .tooltip(t!("share.refresh"))
                        .disabled(self.loading)
                        .on_click(cx.listener(|view, _, _, cx| view.refresh(true, cx))),
                ),
            cx,
        ));
        body = body.child(
            div()
                .px_4()
                .pb_2()
                .text_xs()
                .text_color(cx.theme().colors.muted_foreground)
                .child(detail),
        );
        let units = cx.entity().downgrade();
        let periods = units.clone();
        body =
            body.child(row_divider(cx))
                .child(setting_row(
                    t!("share.models"),
                    Some(tr!("share.limits")),
                    div().max_w(px(300.)).child(choice_button(
                        "share-model",
                        self.model.clone(),
                        Some(tr!("share.all")),
                        self.models.clone(),
                        move |choice, cx| {
                            models
                                .update(cx, |view, cx| {
                                    view.model = choice;
                                    cx.notify();
                                })
                                .ok();
                        },
                    )),
                    cx,
                ))
                .child(row_divider(cx))
                .child(setting_row(
                    t!("share.concurrent"),
                    None,
                    div().w_24().child(Input::new(&self.concurrency).small()),
                    cx,
                ))
                .child(row_divider(cx))
                .child(setting_row(
                    t!("share.budget"),
                    Some(tr!("share.reset")),
                    h_flex()
                        .gap_2()
                        .child(choice_button(
                            "share-period",
                            Some(self.period.clone()),
                            None,
                            vec![
                                ("day".into(), tr!("share.day")),
                                ("month".into(), tr!("share.month")),
                            ],
                            move |choice, cx| {
                                if let Some(period) = choice {
                                    periods
                                        .update(cx, |view, cx| {
                                            view.period = period;
                                            cx.notify()
                                        })
                                        .ok();
                                }
                            },
                        ))
                        .child(div().w_24().child(Input::new(&self.budget).small()))
                        .child(choice_button(
                            "share-unit",
                            Some(self.unit.clone()),
                            None,
                            vec![
                                ("requests".into(), tr!("share.requests")),
                                ("tokens".into(), "Token".into()),
                            ],
                            move |choice, cx| {
                                if let Some(unit) = choice {
                                    units
                                        .update(cx, |view, cx| {
                                            view.unit = unit;
                                            cx.notify()
                                        })
                                        .ok();
                                }
                            },
                        )),
                    cx,
                ))
                .child(row_divider(cx))
                .child(setting_row(
                    t!("share.recipient"),
                    Some(if running {
                        tr!("share.hint")
                    } else {
                        tr!("share.start")
                    }),
                    h_flex()
                        .gap_2()
                        .child(div().w_40().child(Input::new(&self.name).small()))
                        .child(
                            Button::new("generate-share")
                                .primary()
                                .small()
                                .label(t!("share.generate"))
                                .disabled(!running || busy || method.is_empty())
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.generate(method.clone(), cx)
                                })),
                        ),
                    cx,
                ));
        body = body.child(
            div()
                .px_4()
                .pb_2()
                .text_xs()
                .text_color(cx.theme().colors.muted_foreground)
                .child(if running {
                    tr!("share.summary")
                } else {
                    tr!("share.start")
                }),
        );
        if let Some(error) = &self.error {
            body = body.child(
                div()
                    .px_4()
                    .py_2()
                    .text_sm()
                    .text_color(cx.theme().colors.danger)
                    .child(error.clone()),
            );
        }
        for device in &self.data.devices {
            let id = device.id.clone();
            let mut usage = Vec::new();
            if let Some(n) = device.limits.max_concurrent {
                usage.push(t!("share.parallel", n = n).to_string());
            }
            for meter in &device.meters {
                let unit = if meter.unit == "tokens" {
                    "Token".to_string()
                } else {
                    t!("share.requests").to_string()
                };
                usage.push(format!("{} / {} {unit}", meter.used, meter.limit));
            }
            let pending = device.paired_at.is_none();
            let invitation = self
                .invitation
                .as_ref()
                .filter(|inv| inv.id == id && pending);
            let detail = if invitation.is_some() {
                tr!("share.copied")
            } else if pending {
                tr!("share.pending")
            } else {
                tr!("share.paired")
            };
            body = body.child(row_divider(cx)).child(setting_row(
                device.name.clone(),
                None,
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().colors.muted_foreground)
                            .child(usage.join(" · ")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().colors.muted_foreground)
                            .child(detail),
                    )
                    .when_some(invitation, |row, inv| {
                        let link = inv.link.clone();
                        row.child(
                            Button::new(SharedString::from(format!("copy-{id}")))
                                .secondary()
                                .small()
                                .label(t!("share.copy"))
                                .on_click(move |_, window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
                                    window.push_notification(
                                        Notification::success(t!("share.copied")),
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
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.invitation = view.invitation.take().filter(|inv| inv.id != id);
                                run_change(
                                    Change::new(
                                        t!("share.revoke"),
                                        ["remote", "revoke", &id, "--json"],
                                    ),
                                    cx,
                                );
                            })),
                    ),
                cx,
            ));
        }
        if state.target.is_some() {
            body = body.child(row_divider(cx)).child(setting_row(
                t!("share.stop_detail"),
                None,
                Button::new("stop-share")
                    .secondary()
                    .small()
                    .disabled(busy)
                    .label(t!("share.stop"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.invitation = None;
                        run_change(
                            Change::new(t!("share.stop"), ["remote", "unshare", "--json"]),
                            cx,
                        );
                    })),
                cx,
            ));
        }
        section(t!("share.title"), None, body, cx)
    }
}
