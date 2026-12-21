use super::*;

impl PluginDetail {
    pub(super) fn load_accounts(&mut self, plugin: &NativePluginSummary, cx: &mut Context<Self>) {
        if !plugin.enabled || !account_capable(plugin) {
            return;
        }
        if plugin.allows("auth.checkin@1") && self.checkins.begin() {
            let args = self.account_args(&["checkin", "status"], None);
            let task = query::<NativeCheckins>(args, cx);
            cx.spawn(async move |view, cx| {
                let result = task.await;
                let _ = view.update(cx, |detail, cx| {
                    detail.checkins.finish(result);
                    cx.notify();
                });
            })
            .detach();
        }
        if plugin.allows("auth.vendor_cli@1") && self.vendor_cli.begin() {
            let args = self.account_args(&["vendor-cli", "status"], None);
            let task = query::<NativeVendorCli>(args, cx);
            cx.spawn(async move |view, cx| {
                let result = task.await;
                let _ = view.update(cx, |detail, cx| {
                    detail.vendor_cli.finish(result);
                    cx.notify();
                });
            })
            .detach();
        }
        self.load_profiles(cx);
    }

    fn load_profiles(&mut self, cx: &mut Context<Self>) {
        if !self.profiles.begin() {
            return;
        }
        let purpose = self.account_purpose.clone();
        if self
            .installed(cx)
            .is_some_and(|plugin| plugin.allows("auth.actions@1"))
        {
            self.load_account_actions(cx);
        }
        let args = self.account_args(&["list"], purpose.as_deref());
        let task = query::<NativeAccountProfiles>(args, cx);
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |detail, cx| {
                let retry = detail.profiles.finish(result);
                if retry || detail.account_purpose != purpose {
                    detail.load_profiles(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_account_actions(&mut self, cx: &mut Context<Self>) {
        if !self.account_actions.begin() {
            return;
        }
        let purpose = self.account_purpose.clone();
        let task =
            query::<NativeAccountActions>(self.account_args(&["actions"], purpose.as_deref()), cx);
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |detail, cx| {
                let repeat = detail.account_actions.finish(result);
                if repeat || detail.account_purpose != purpose {
                    detail.load_account_actions(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn account_args(&self, command: &[&str], purpose: Option<&str>) -> Vec<String> {
        let mut args = vec![
            "plugin".into(),
            "account".into(),
            format!("--id={}", self.id),
            "--json".into(),
        ];
        if let Some(purpose) = purpose {
            args.push(format!("--purpose={purpose}"));
        }
        args.extend(command.iter().map(ToString::to_string));
        args
    }

    fn change_account(&mut self, command: &[&str], purpose: Option<&str>, cx: &mut Context<Self>) {
        let args = self.account_args(command, purpose);
        let change = Change::new(t!("plugins.account.change"), args);
        let id = self.id.clone();
        let job = self
            .page
            .update(cx, |page, cx| page.apply_change(Some(id), change, cx));
        if let Some(job) = job {
            cx.spawn(async move |view, cx| {
                if job.await.is_ok() {
                    let _ = view.update(cx, |detail, cx| {
                        if let Some(plugin) = detail.installed(cx).cloned() {
                            detail.load_accounts(&plugin, cx);
                            detail.load_views(&plugin, cx);
                        }
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }

    pub(super) fn account_controls(
        &self,
        plugin: &NativePluginSummary,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !plugin.enabled || !account_capable(plugin) {
            return None;
        }
        let busy = is_busy(cx);
        let mut content = v_flex()
            .gap_2()
            .child(div().font_semibold().child(t!("plugins.account.title")));
        if self.profiles.loading {
            content = content.child(Skeleton::new().h_10());
        }
        if let Some(profiles) = &self.profiles.value {
            for profile in &profiles.profiles {
                let name = profile.name.clone();
                let purpose = self.account_purpose.clone();
                let action = if profile.selected {
                    plugin.allows("auth.refresh@1").then(|| {
                        Button::new("plugin-account-refresh")
                            .small()
                            .label(t!("plugins.account.refresh"))
                            .disabled(busy)
                            .on_click(cx.listener(move |detail, _, _, cx| {
                                detail.change_account(&["refresh"], purpose.as_deref(), cx);
                            }))
                    })
                } else {
                    Some(
                        Button::new(SharedString::from(format!("plugin-account-use-{name}")))
                            .small()
                            .label(t!("plugins.account.select"))
                            .disabled(busy)
                            .on_click(cx.listener(move |detail, _, _, cx| {
                                detail.change_account(&["use", &name], purpose.as_deref(), cx);
                            })),
                    )
                };
                content = content.child(
                    h_flex()
                        .gap_3()
                        .child(div().flex_1().child(profile.name.clone()))
                        .when(profile.selected, |row| {
                            row.child(div().child(t!("plugins.account.current")))
                        })
                        .children(action),
                );
            }
        }
        if let Some(checkins) = &self.checkins.value {
            content = content.child(self.checkin_controls(checkins, busy, cx));
        }
        content = content.children(self.vendor_controls(busy, cx));
        if let Some(error) = self
            .profiles
            .error
            .as_ref()
            .or(self.checkins.error.as_ref())
        {
            content = content.child(div().child(error.clone()));
        }
        Some(content.into_any_element())
    }

    fn vendor_controls(&self, busy: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut controls = Vec::new();
        if let Some(actions) = &self.account_actions.value {
            for action in &actions.actions {
                let args = vec![
                    "action".to_owned(),
                    action.id.clone(),
                    "--confirm".into(),
                    format!("--confirmation={}", action.confirmation),
                ];
                let label = plugin_text(&action.label);
                let description = action
                    .confirm
                    .as_deref()
                    .map(plugin_text)
                    .unwrap_or_else(|| label.clone());
                let purpose = self.account_purpose.clone();
                let dialog_label = label.clone();
                controls.push(
                    Button::new(SharedString::from(format!("account-action-{}", action.id)))
                        .small()
                        .label(label)
                        .disabled(busy)
                        .on_click(cx.listener(move |detail, _, window, cx| {
                            detail.confirm_account_change(
                                dialog_label.clone(),
                                description.clone(),
                                args.clone(),
                                purpose.clone(),
                                window,
                                cx,
                            );
                        }))
                        .into_any_element(),
                );
            }
        }
        if let Some(vendor) = &self.vendor_cli.value {
            if vendor.installed {
                controls.push(
                    div()
                        .child(t!("plugins.account.cli_installed"))
                        .into_any_element(),
                );
            } else {
                controls.push(
                    Button::new("plugin-vendor-cli-install")
                        .small()
                        .label(t!("plugins.account.cli_install"))
                        .disabled(busy)
                        .on_click(cx.listener(|detail, _, window, cx| {
                            detail.confirm_account_change(
                                t!("plugins.account.cli_install").into(),
                                t!("plugins.account.cli_confirm").into(),
                                ["vendor-cli", "install", "--confirm"]
                                    .map(str::to_owned)
                                    .to_vec(),
                                None,
                                window,
                                cx,
                            );
                        }))
                        .into_any_element(),
                );
            }
        }
        controls
    }

    fn confirm_account_change(
        &self,
        label: SharedString,
        description: SharedString,
        args: Vec<String>,
        purpose: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            let args = args.clone();
            let purpose = purpose.clone();
            dialog
                .title(label.clone())
                .description(description.clone())
                .confirm()
                .ok_text(label.clone())
                .cancel_text(t!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    let _ = weak.update(cx, |detail, cx| {
                        detail.change_account(&args, purpose.as_deref(), cx)
                    });
                    true
                })
        });
    }

    fn checkin_controls(
        &self,
        checkins: &NativeCheckins,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let save = Button::new("plugin-checkin-save")
            .small()
            .label(t!("plugins.account.save_schedule"))
            .disabled(busy)
            .on_click(cx.listener(|detail, _, _, cx| {
                let at = detail.checkin_time.read(cx).value().to_string();
                let zone = detail.checkin_timezone.read(cx).value().to_string();
                detail.change_account(
                    &[
                        "checkin",
                        "schedule",
                        &format!("--at={at}"),
                        &format!("--timezone={zone}"),
                    ],
                    None,
                    cx,
                );
            }));
        let mut section = v_flex().gap_2().child(
            h_flex()
                .gap_2()
                .child(Input::new(&self.checkin_time).small().disabled(busy))
                .child(Input::new(&self.checkin_timezone).small().disabled(busy))
                .child(save),
        );
        if let Some(schedule) = &checkins.schedule {
            section = section.child(
                h_flex()
                    .gap_2()
                    .child(div().child(format!("{} {}", schedule.time, schedule.timezone)))
                    .child(
                        Button::new("plugin-checkin-clear")
                            .small()
                            .label(t!("plugins.account.clear_schedule"))
                            .disabled(busy)
                            .on_click(cx.listener(|detail, _, _, cx| {
                                detail.change_account(&["checkin", "clear-schedule"], None, cx);
                            })),
                    ),
            );
        }
        for account in &checkins.accounts {
            let slot = account.slot.clone();
            let toggle_slot = slot.clone();
            let enabled = account.enabled;
            section = section.child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new(SharedString::from(format!("plugin-account-slot-{slot}")))
                            .small()
                            .ghost()
                            .label(account.slot.clone())
                            .disabled(busy)
                            .on_click(cx.listener(move |detail, _, _, cx| {
                                detail.account_purpose = Some(slot.clone());
                                detail.load_profiles(cx);
                            })),
                    )
                    .child(div().child(account.outcome.clone().unwrap_or_default()))
                    .child(
                        Button::new(SharedString::from(format!(
                            "plugin-account-checkin-{}",
                            account.slot
                        )))
                        .small()
                        .label(if enabled {
                            t!("plugins.account.pause")
                        } else {
                            t!("plugins.account.resume")
                        })
                        .disabled(busy)
                        .on_click(cx.listener(
                            move |detail, _, _, cx| {
                                let operation = if enabled { "disable" } else { "enable" };
                                detail.change_account(
                                    &["checkin", operation],
                                    Some(&toggle_slot),
                                    cx,
                                );
                            },
                        )),
                    ),
            );
        }
        section.into_any_element()
    }
}

fn account_capable(plugin: &NativePluginSummary) -> bool {
    [
        "auth.browser@1",
        "auth.refresh@1",
        "auth.checkin@1",
        "auth.calls@1",
        "auth.interactive@1",
        "auth.import@1",
        "auth.actions@1",
        "auth.vendor_cli@1",
    ]
    .iter()
    .any(|grant| plugin.allows(grant))
}
