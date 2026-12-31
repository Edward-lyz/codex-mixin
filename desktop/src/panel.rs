//! The status panel that drops from the tray icon: gateway switch, quota
//! dashboard and quick actions.

use crate::provider_order::{self as order, List};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Bounds, Context, ElementId, Global,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions, div, point, prelude::FluentBuilder as _, px, size,
};
#[cfg(target_os = "macos")]
use objc2::{MainThreadMarker, rc::Retained};
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSApplication, NSWindow};
use rust_i18n::t;

use crate::console::{Console, Page};
use crate::model::ServiceStatus;
use crate::quota_card::{QuotaCardDensity, render_quota_card};
use crate::store::{Change, Store};
use crate::theme;
use crate::tr;
use crate::widgets::{provider_glyph_for, status_dot};

pub const PANEL_WIDTH: f32 = 360.0;
#[cfg(not(target_os = "macos"))]
pub const PANEL_HEIGHT: f32 = 420.0;
#[cfg(target_os = "macos")]
const PANEL_HEIGHT: f32 = 224.0;
#[cfg(target_os = "macos")]
const MAX_QUOTA_HEIGHT: Pixels = px(320.0);
/// Gap between the menu bar and the panel's top edge.
const PANEL_OFFSET: f32 = 6.0;
#[cfg(target_os = "macos")]
const PANEL_TITLE: &str = "Codex Mixin Provider Usage";
/// Distinguishes each freshly opened panel from a window that AppKit has
/// closed but not yet released, so the title lookup finds the new one.
#[cfg(target_os = "macos")]
static PANEL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct PanelWindow {
    handle: AnyWindowHandle,
    #[cfg(target_os = "macos")]
    native: Option<Retained<NSWindow>>,
}

impl Global for PanelWindow {}

struct OpeningPanel(bool);
impl Global for OpeningPanel {}

/// Drops the panel global if the status panel window closed outside `close` or
/// `close_window`, so the retained native `NSWindow` handle is never leaked.
pub(crate) fn cleanup_closed(cx: &mut App) {
    let open = cx
        .try_global::<PanelWindow>()
        .is_some_and(|panel| cx.windows().contains(&panel.handle));
    if !open && cx.has_global::<PanelWindow>() {
        cx.remove_global::<PanelWindow>();
    }
}

/// Removes `handle` and clears the panel global when it is the status panel,
/// so a window closed through a shared shortcut leaves no state behind.
pub(crate) fn close_window(handle: AnyWindowHandle, cx: &mut App) {
    if cx
        .try_global::<PanelWindow>()
        .is_some_and(|panel| panel.handle == handle)
    {
        cx.remove_global::<PanelWindow>();
    }
    let _ = handle.update(cx, |_, window, _| window.remove_window());
}

/// Which provider(s) the quota section shows; `None` shows all providers.
struct SelectedProvider(Option<String>);

impl Global for SelectedProvider {}

/// Opens the panel under `anchor`, or closes it when it is already open.
pub fn toggle(anchor: Option<Point<Pixels>>, cx: &mut App) {
    if cx.has_global::<OpeningPanel>() {
        let opening = cx.global_mut::<OpeningPanel>();
        opening.0 = !opening.0;
        return;
    }
    let origin = anchor.map_or_else(
        || point(px(0.0), px(0.0)),
        |anchor| {
            point(
                anchor.x - px(PANEL_WIDTH / 2.0),
                anchor.y + px(PANEL_OFFSET),
            )
        },
    );
    if let Some(panel) = cx.try_global::<PanelWindow>() {
        let handle = panel.handle;
        if handle.update(cx, |_, window, cx| close(window, cx)).is_ok() {
            return;
        }
        cx.remove_global::<PanelWindow>();
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            origin,
            size(px(PANEL_WIDTH), px(PANEL_HEIGHT)),
        ))),
        titlebar: None,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        focus: true,
        // On macOS, install the handle and the focus observer before showing.
        show: !cfg!(target_os = "macos"),
        window_background: if cfg!(target_os = "macos") {
            WindowBackgroundAppearance::Opaque
        } else {
            WindowBackgroundAppearance::Transparent
        },
        ..Default::default()
    };
    #[cfg(target_os = "macos")]
    let title = format!(
        "{PANEL_TITLE} {}",
        PANEL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    #[cfg(target_os = "macos")]
    let window_title = title.clone();
    cx.set_global(OpeningPanel(true));
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        #[cfg(target_os = "macos")]
        window.set_window_title(&window_title);
        theme::follow_system_appearance(window, cx);
        cx.new(|cx| StatusPanel::new(window, cx))
    });
    cx.spawn(async move |cx| {
        let result = opened.await;
        cx.update(move |cx| {
            let show = cx.remove_global::<OpeningPanel>().0;
            match result {
                Ok((handle, _)) if !show => {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
                Ok((handle, _)) => {
                    #[cfg(target_os = "macos")]
                    let native = MainThreadMarker::new().and_then(|marker| {
                        NSApplication::sharedApplication(marker)
                            .windows()
                            .iter()
                            .find(|window| window.title().to_string() == title)
                            .inspect(|window| window.setExcludedFromWindowsMenu(true))
                    });
                    cx.set_global(PanelWindow {
                        handle,
                        #[cfg(target_os = "macos")]
                        native: native.clone(),
                    });
                    #[cfg(target_os = "macos")]
                    {
                        let _ = handle.update(cx, |_, window, _| window.refresh());
                        if let Some(native) = native {
                            native.makeKeyAndOrderFront(None);
                        } else {
                            let _ = handle.update(cx, |_, window, _| window.activate_window());
                        }
                    }
                    #[cfg(not(target_os = "macos"))]
                    cx.activate(true);
                }
                Err(error) => eprintln!("cannot open the status panel: {error:#}"),
            }
        });
    })
    .detach();
}

fn close(window: &mut Window, cx: &mut App) {
    // A deferred close can run after a newer panel replaced this one.
    let current = cx
        .try_global::<PanelWindow>()
        .is_some_and(|panel| panel.handle == window.window_handle());
    if current {
        cx.remove_global::<PanelWindow>();
    }
    // Tearing the window down frees its Metal layer and backing surfaces
    // instead of keeping a hidden popover alive between openings.
    window.remove_window();
}

pub struct StatusPanel {
    action_error: Option<SharedString>,
    authorizing_startup: bool,
    held_focus: bool,
    editing_order: bool,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy)]
enum AfterGatewayAction {
    Lightweight,
    Quit,
}

impl StatusPanel {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = Store::global(cx);
        let observe = cx.observe(&store, |_, store, cx| {
            request_quotas(&store, false, cx);
            cx.notify();
        });
        // Clicking anywhere else dismisses the panel, like a menu.
        let activation = cx.observe_window_activation(window, |panel, window, cx| {
            // Closing from inside the activation change would free the
            // window while AppKit is still delivering it; wait one turn.
            if window.is_window_active() {
                panel.held_focus = true;
            } else if std::mem::take(&mut panel.held_focus) && !panel.authorizing_startup {
                let view = cx.entity().downgrade();
                window.defer(cx, move |window, cx| {
                    let dismiss = view.upgrade().is_some_and(|view| {
                        let panel = view.read(cx);
                        !panel.held_focus && !panel.authorizing_startup
                    });
                    if dismiss && !window.is_window_active() {
                        close(window, cx);
                    }
                });
            }
        });
        store.update(cx, Store::refresh_status);
        // The tray is a quota surface. Opening it must not start dashboard plugins.
        request_quotas(&store, true, cx);
        Self {
            action_error: None,
            authorizing_startup: false,
            held_focus: window.is_window_active(),
            editing_order: false,
            _subscriptions: vec![observe, activation],
        }
    }

    fn gateway_action(
        &mut self,
        change: Change,
        after: AfterGatewayAction,
        cx: &mut Context<Self>,
    ) {
        self.action_error = None;
        self.authorizing_startup = change.repair_startup_on_denied;
        let task = Store::global(cx).update(cx, |store, cx| store.run(change, cx));
        cx.spawn(async move |panel, cx| {
            let outcome = task.await.map_err(|error| error.message).and_then(|_| {
                if matches!(after, AfterGatewayAction::Lightweight) {
                    crate::startup::enter_lightweight().map_err(|error| {
                        t!(
                            "panel.lightweight_preference_failed",
                            error = error.to_string()
                        )
                        .into_owned()
                    })?;
                }
                Ok(())
            });
            match outcome {
                Ok(()) => cx.update(|cx| cx.quit()),
                Err(message) => {
                    let _ = panel.update(cx, |panel, cx| {
                        panel.action_error = Some(message.into());
                        panel.authorizing_startup = false;
                        cx.notify();
                    });
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn confirm_lightweight(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = cx.entity().downgrade();
        #[cfg(windows)]
        window.open_dialog(cx, move |dialog, _, _| {
            let session_panel = panel.clone();
            let login_panel = panel.clone();
            dialog
                .title(tr!("panel.lightweight"))
                .w(px(346.0))
                .child(
                    div()
                        .text_sm()
                        .child(tr!("panel.lightweight_windows_detail")),
                )
                .footer(
                    h_flex()
                        .w_full()
                        .gap_1()
                        .justify_end()
                        .child(
                            Button::new("cancel-lightweight")
                                .ghost()
                                .small()
                                .label(tr!("common.cancel"))
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("lightweight-session")
                                .secondary()
                                .small()
                                .label(tr!("panel.lightweight_session"))
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = session_panel.update(cx, |panel, cx| {
                                        panel.gateway_action(
                                            Change::new(
                                                t!("panel.lightweight_session"),
                                                ["service", "start", "--managed", "--json"],
                                            ),
                                            AfterGatewayAction::Quit,
                                            cx,
                                        );
                                    });
                                }),
                        )
                        .child(
                            Button::new("lightweight-login")
                                .primary()
                                .small()
                                .label(tr!("panel.lightweight_login"))
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = login_panel.update(cx, |panel, cx| {
                                        panel.start_lightweight_at_login(true, cx);
                                    });
                                }),
                        ),
                )
        });
        #[cfg(not(windows))]
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let panel = panel.clone();
            dialog
                .title(tr!("panel.lightweight"))
                .description(tr!("panel.lightweight_detail"))
                .confirm()
                .ok_text(t!("panel.lightweight"))
                .cancel_text(t!("common.cancel"))
                .on_ok(move |_, _, cx| {
                    let _ =
                        panel.update(cx, |panel, cx| panel.start_lightweight_at_login(false, cx));
                    true
                })
        });
    }

    fn start_lightweight_at_login(&mut self, repair: bool, cx: &mut Context<Self>) {
        let mut change = Change::new(
            t!("panel.lightweight"),
            ["service", "autostart", "enable", "--json"],
        );
        change.repair_startup_on_denied = repair;
        self.gateway_action(change, AfterGatewayAction::Lightweight, cx);
    }
}

/// Refresh on open or explicit request without clearing the pinned reading.
/// Observations only fetch newly available providers.
fn request_quotas(store: &gpui_kit::Entity<Store>, refresh: bool, cx: &mut App) {
    let state = store.read(cx);
    let missing: Vec<String> = state
        .providers
        .value
        .as_ref()
        .map(|list| {
            list.providers
                .iter()
                .filter(|provider| {
                    provider.enabled
                        && !state.tray_hidden.contains(&provider.id)
                        && (refresh || !state.quotas.contains_key(&provider.id))
                })
                .map(|provider| provider.id.clone())
                .collect()
        })
        .unwrap_or_default();
    if missing.is_empty() {
        return;
    }
    let store = store.clone();
    cx.defer(move |cx| {
        store.update(cx, |store, cx| {
            for id in &missing {
                if !store.tray_hidden.contains(id) && (refresh || !store.quotas.contains_key(id)) {
                    store.refresh_quota(id, cx);
                }
            }
        });
    });
}

/// Title and detail lines for the gateway, following the menu wording.
pub(crate) fn gateway_summary(
    status: Option<&ServiceStatus>,
    error: Option<&SharedString>,
) -> (SharedString, SharedString, bool) {
    let Some(status) = status else {
        let detail = error.cloned().unwrap_or_else(|| t!("panel.reading").into());
        return (t!("panel.status_unknown").into(), detail, false);
    };
    if !status.configured {
        return (
            t!("panel.waiting_config").into(),
            t!("panel.waiting_config_detail").into(),
            false,
        );
    }
    let running = status.is_running();
    if let Some(address) = &status.gateway_bind_pending {
        return (
            tr!("panel.saved_bind"),
            t!("panel.saved_bind_detail", address = address).into(),
            running,
        );
    }
    let degraded = status.degraded_providers();
    let title: SharedString = if running && degraded > 0 {
        t!("panel.running_with_issues", count = degraded).into()
    } else if running && status.provider_readiness.as_deref() == Some("disabled") {
        t!("panel.running_no_provider").into()
    } else if running {
        t!("panel.running").into()
    } else if status.gateway.as_deref() == Some("unresponsive") {
        t!("panel.unresponsive").into()
    } else {
        t!("panel.stopped").into()
    };
    let detail = error
        .cloned()
        .or_else(|| {
            status
                .error
                .as_ref()
                .filter(|_| status.gateway.as_deref() != Some("stopped"))
                .map(|message| SharedString::from(message.clone()))
        })
        .unwrap_or_else(|| tr!("panel.stopped_detail"));
    (title, detail, running)
}

impl StatusPanel {
    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let store = Store::global(cx).read(cx);
        let status = store.service.value.as_ref();
        let (title, detail, running) = gateway_summary(status, store.service.error.as_ref());
        let configured = status.is_some_and(|status| status.configured);
        let busy = store.busy();
        let unresponsive =
            status.is_some_and(|status| status.gateway.as_deref() == Some("unresponsive"));
        let dot = if !configured || unresponsive {
            colors.warning
        } else if running {
            colors.success
        } else {
            colors.muted_foreground
        };
        let detail = self.action_error.clone().or_else(|| {
            busy.as_ref()
                .map(|(label, progress)| progress.clone().unwrap_or_else(|| label.clone()))
                .or_else(|| (unresponsive || store.service.error.is_some()).then_some(detail))
        });

        v_flex()
            .gap_1()
            .px_1()
            .pb_2()
            .border_b_1()
            .border_color(colors.border)
            .child(
                h_flex()
                    .gap_2p5()
                    .child(crate::windmill::mark(px(24.0), None))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().font_semibold().child("Codex Mixin"))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(status_dot(dot))
                                    .child(div().truncate().child(title)),
                            ),
                    ),
            )
            .when(store.pin_save_failed, |header| {
                header.child(
                    div()
                        .text_xs()
                        .text_color(colors.danger)
                        .child(t!("tray.pin_save_failed")),
                )
            })
            .when(store.hidden_save_failed, |header| {
                header.child(
                    h_flex()
                        .gap_1()
                        .justify_between()
                        .text_xs()
                        .text_color(colors.danger)
                        .child(div().flex_1().child(t!("panel.visibility_failed")))
                        .child(order::retry_save(
                            crate::preferences::Preference::Hidden,
                            "retry-hidden",
                        )),
                )
            })
            .when(store.order_save_failed, |header| {
                header.child(
                    h_flex()
                        .gap_1()
                        .justify_between()
                        .text_xs()
                        .text_color(colors.danger)
                        .child(div().flex_1().child(t!("panel.order_failed")))
                        .child(order::retry_save(
                            crate::preferences::Preference::TrayOrder,
                            "retry-trayorder",
                        )),
                )
            })
            .when_some(detail, |header, detail| {
                let is_error =
                    self.action_error.is_some() || store.service.error.is_some() || unresponsive;
                let summary = if is_error && crate::cli::startup_task_access_denied(&detail) {
                    tr!("panel.startup_access_denied")
                } else {
                    SharedString::from(
                        detail
                            .lines()
                            .find(|line| !line.trim().is_empty())
                            .unwrap_or_default()
                            .trim()
                            .to_owned(),
                    )
                };
                header.child(
                    div()
                        .id("gateway-detail")
                        .truncate()
                        .text_xs()
                        .text_color(if is_error {
                            colors.danger
                        } else {
                            colors.muted_foreground
                        })
                        .child(summary)
                        .when(!detail.is_empty(), |summary| {
                            summary.tooltip(move |window, cx| {
                                Tooltip::new(detail.clone()).build(window, cx)
                            })
                        }),
                )
            })
    }

    /// Provider filter tabs ("All" + per-provider icons) and compact quota
    /// cards with pace progress bars.
    fn render_quotas(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let store = Store::global(cx).read(cx);
        if self.editing_order {
            let done = Button::new("order-done")
                .secondary()
                .xsmall()
                .label(tr!("panel.order_done"))
                .on_click(cx.listener(|panel, _, _, cx| {
                    panel.editing_order = false;
                    cx.notify();
                }));
            return v_flex().child(order::editor(List::Tray, done, cx));
        }
        let providers = order::quota_rows(store);
        // Keep an escape hatch when a provider is disabled, fails or drops a
        // quota window. The pin otherwise lives beside its numeric row.
        let missing_pin = !store.providers.loading
            && store.visible_pin().is_some_and(|(id, key)| {
                !providers.iter().any(|(provider, snapshot)| {
                    provider.id == *id
                        && (snapshot.loading
                            || (snapshot.error.is_none()
                                && snapshot.value.iter().flatten().any(|entry| {
                                    entry.quota_id.as_ref() == Some(key)
                                        && entry.reading().is_some()
                                })))
                })
            });
        let section = v_flex().gap_2().when(missing_pin, |section| {
            section.child(
                Button::new("clear-missing-pin")
                    .ghost()
                    .small()
                    .icon(IconName::PinOff)
                    .label(tr!("tray.unavailable"))
                    .tooltip(tr!("tray.unpin"))
                    .accessibility_label(tr!("tray.unpin"))
                    .on_click(|_, _, cx| {
                        Store::global(cx).update(cx, |store, cx| {
                            store.pinned_quota = None;
                            store.save_preference(crate::preferences::Preference::Pin, cx);
                        });
                    }),
            )
        });
        let manage = Button::new("panel-edit-order")
            .ghost()
            .xsmall()
            .icon(IconName::ArrowUpDown)
            .label(tr!("panel.manage"))
            .tooltip(tr!("panel.visibility_hint"))
            .on_click(cx.listener(|panel, _, _, cx| {
                panel.editing_order = true;
                cx.notify();
            }));
        if providers.is_empty() && order::has_hidden(store) {
            return section.child(
                h_flex()
                    .px_2()
                    .py_2()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .child(t!("panel.hidden_all")),
                    )
                    .child(manage),
            );
        }
        if providers.is_empty() {
            return section.child(
                div()
                    .px_2()
                    .py_3()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(t!("panel.no_quota")),
            );
        }

        let chosen = cx
            .try_global::<SelectedProvider>()
            .and_then(|state| state.0.clone())
            .filter(|id| providers.iter().any(|(provider, _)| &provider.id == id));
        let any_loading = providers.iter().any(|(_, snapshot)| snapshot.loading);

        let all_active = chosen.is_none();
        let all_tab = div()
            .id("quota-tab-all")
            .h(px(28.0))
            .px_2()
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .text_xs()
            .font_medium()
            .when(all_active, |tab| {
                tab.bg(colors.accent).text_color(colors.foreground)
            })
            .when(!all_active, |tab| {
                tab.text_color(colors.muted_foreground)
                    .hover(|style| style.bg(colors.accent.opacity(0.6)))
            })
            .child(t!("panel.quota_all"))
            .on_click(cx.listener(|_, _, _, cx| {
                cx.set_global(SelectedProvider(None));
                cx.notify();
            }));

        let provider_tabs = providers.iter().map(|(provider, snapshot)| {
            let active = chosen.as_deref() == Some(provider.id.as_str());
            let entries = snapshot.value.as_deref().unwrap_or_default();
            let warning = snapshot.error.is_some()
                || entries.iter().any(crate::model::QuotaEntry::is_warning);
            let id = provider.id.clone();
            let name = provider.display_name.clone();
            div()
                .id(ElementId::Name(format!("quota-tab-{id}").into()))
                .relative()
                .size(px(28.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .cursor_pointer()
                .when(active, |tab| tab.bg(colors.accent))
                .when(!active, |tab| {
                    tab.hover(|style| style.bg(colors.accent.opacity(0.6)))
                })
                .child(provider_glyph_for(
                    provider,
                    16.0,
                    if active {
                        colors.foreground
                    } else {
                        colors.muted_foreground
                    },
                    cx,
                ))
                .when(warning, |tab| {
                    tab.child(
                        div()
                            .absolute()
                            .top(px(3.0))
                            .right(px(3.0))
                            .size(px(6.0))
                            .rounded_full()
                            .bg(colors.danger),
                    )
                })
                .when(providers.len() > 1, |tab| {
                    order::draggable(tab, provider, List::TrayTabs)
                })
                .tooltip(move |window, cx| Tooltip::new(name.clone()).build(window, cx))
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.set_global(SelectedProvider(Some(id.clone())));
                    cx.notify();
                }))
        });

        let tab_row = h_flex()
            .gap_1p5()
            .px_0p5()
            .items_center()
            .child(
                h_flex()
                    .id("quota-tabs")
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .overflow_x_scroll()
                    .when(providers.len() > 1, |row| row.child(all_tab))
                    .children(provider_tabs),
            )
            .child(manage)
            .child(
                Button::new("panel-refresh-quotas")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RefreshCw)
                    .loading(any_loading)
                    .tooltip(tr!("panel.refresh_quotas"))
                    .accessibility_label(tr!("panel.refresh_quotas"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        request_quotas(&Store::global(cx), true, cx);
                    })),
            );

        let cards: Vec<AnyElement> = providers
            .iter()
            .filter(|(provider, _)| {
                chosen
                    .as_deref()
                    .is_none_or(|selected| selected == provider.id.as_str())
            })
            .map(|(provider, snapshot)| {
                render_quota_card(
                    provider,
                    Some(snapshot),
                    QuotaCardDensity::Compact,
                    None,
                    None,
                    cx,
                )
            })
            .collect();

        section
            .child(tab_row)
            .child(v_flex().gap_3().children(cards))
    }

    fn render_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let store = Store::global(cx).read(cx);
        let configured = store
            .service
            .value
            .as_ref()
            .is_some_and(|status| status.configured);
        let busy = store.busy().is_some();
        let actions = [
            (
                Button::new("open-settings").on_click(|_, window, cx| {
                    close(window, cx);
                    Console::open(Some(Page::Settings), cx);
                }),
                IconName::Settings,
                tr!("panel.settings"),
            ),
            (
                Button::new("lightweight")
                    .disabled(!configured || busy)
                    .on_click(cx.listener(|panel, _, window, cx| {
                        panel.confirm_lightweight(window, cx);
                    })),
                IconName::Leaf,
                tr!("panel.lightweight"),
            ),
            (
                Button::new("quit")
                    .disabled(busy)
                    .on_click(cx.listener(|panel, _, _, cx| {
                        panel.gateway_action(
                            Change::new(
                                t!("panel.quit"),
                                [
                                    "service",
                                    "stop",
                                    "--managed",
                                    "--allow-codex-disconnect",
                                    "--json",
                                ],
                            ),
                            AfterGatewayAction::Quit,
                            cx,
                        );
                    })),
                IconName::Power,
                tr!("panel.quit"),
            ),
        ];
        v_flex()
            .pt_1()
            .border_t_1()
            .border_color(colors.border)
            .children(actions.into_iter().map(|(button, icon, label)| {
                button
                    .ghost()
                    .small()
                    .w_full()
                    .h(px(30.0))
                    .text_sm()
                    .accessibility_label(label.clone())
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(Icon::new(icon).small().text_color(colors.muted_foreground))
                            .child(label),
                    )
            }))
    }
}

impl Render for StatusPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let quotas = div().id("panel-quotas").overflow_y_scroll();
        #[cfg(target_os = "macos")]
        let quotas = quotas.flex_none().max_h(MAX_QUOTA_HEIGHT);
        #[cfg(not(target_os = "macos"))]
        let quotas = quotas.flex_1().min_h_0();
        #[cfg(any(target_os = "macos", feature = "gpui-fast"))]
        let tabular_figures =
            gpui_kit::FontFeatures::new([(gpui_kit::FontFeatureTag::expect_valid(*b"tnum"), 1)]);
        #[cfg(not(any(target_os = "macos", feature = "gpui-fast")))]
        let tabular_figures =
            gpui_kit::FontFeatures(std::sync::Arc::new(vec![("tnum".to_string(), 1)]));
        let content = v_flex()
            .w_full()
            .when(!cfg!(target_os = "macos"), gpui_kit::Styled::h_full)
            .p_3()
            .gap_1()
            // Tabular figures keep percentages and reset times aligned.
            .font_features(tabular_figures)
            .bg(colors.popover)
            .text_color(colors.popover_foreground)
            .when(!cfg!(target_os = "macos"), |panel| {
                panel.rounded_lg().border_1().border_color(colors.border)
            })
            .child(self.render_header(cx))
            .child(quotas.py_2().child(self.render_quotas(cx)))
            .child(self.render_actions(cx));
        let panel = div().size_full();
        #[cfg(target_os = "macos")]
        let panel = panel
            .bg(colors.popover)
            .on_children_prepainted(|bounds, window, cx| {
                let [content] = bounds.as_slice() else {
                    return;
                };
                let handle = window.window_handle();
                let Some(native) = cx
                    .try_global::<PanelWindow>()
                    .filter(|panel| panel.handle == handle)
                    .and_then(|panel| panel.native.clone())
                else {
                    return;
                };
                let height = f64::from(content.size.height).ceil();
                if (native.frame().size.height - height).abs() < 0.5 {
                    return;
                }
                // Resize after painting, preserving the top edge under the menu bar.
                cx.spawn(async move |cx| {
                    let live = cx.update(|cx| {
                        cx.try_global::<PanelWindow>()
                            .is_some_and(|panel| panel.handle == handle)
                    });
                    if !live || !native.isVisible() {
                        return;
                    }
                    let mut frame = native.frame();
                    frame.origin.y += frame.size.height - height;
                    frame.size.height = height;
                    native.setFrame_display(frame, true);
                })
                .detach();
            });
        panel.child(content)
    }
}
