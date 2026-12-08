//! The console window: a title bar with page navigation. The providers page
//! stays resident; every other page is built on demand and released when the
//! user leaves it, so only the page on screen costs memory.

use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::motion::transition;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme as _, Icon, StyledExt as _, TitleBar, WindowExt as _, h_flex, input, v_flex,
};
use gpui_kit::{
    ActivationPolicy, Animation, AnimationExt as _, AnyElement, AnyWindowHandle, App,
    AppContext as _, Bounds, ClipboardItem, Context, Entity, FontFeatures, Global,
    InteractiveElement as _, IntoElement, KeyBinding, Menu, MenuItem, OsAction, ParentElement as _,
    Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    SystemMenuType, Task, Window, WindowBackgroundAppearance, WindowBounds, WindowOptions, div,
    prelude::FluentBuilder as _, px, size,
};
use rust_i18n::t;

use crate::pages::{
    agents::AgentsPage, context::ContextPage, plugins::PluginsPage, providers::ProvidersPage,
    routing::RoutingPage, settings::SettingsPage, usage::UsagePage,
};
use crate::store::{Store, StoreEvent};
use crate::theme;
use crate::updater::APP_VERSION;
use crate::widgets::status_dot;
use crate::windmill;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Page {
    Providers,
    Agents,
    Plugins,
    Usage,
    Context,
    Routing,
    Settings,
}

const PAGES: [Page; 7] = [
    Page::Providers,
    Page::Agents,
    Page::Plugins,
    Page::Usage,
    Page::Context,
    Page::Routing,
    Page::Settings,
];

pub(crate) const SIDEBAR_WIDTH: f32 = 212.0;
const PROVIDER_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Gap between the page sheet and the window edges.
pub(crate) const SHEET_INSET: f32 = 8.0;
/// Space above page content inside the sheet: the rest of the drag strip,
/// which the title bar overlay covers.
const SHEET_HEADROOM: f32 = 14.0;
const NAV_ITEM_HEIGHT: f32 = 29.0;
/// Item height plus the gap between items.
const NAV_STEP: f32 = 31.0;
/// Height of the traffic-light strip; matches GPUI Kit's title bar.
const TITLE_BAR_HEIGHT: Pixels = px(38.0);

impl Page {
    fn icon(self) -> IconName {
        match self {
            Page::Providers => IconName::Server,
            Page::Agents => IconName::Bot,
            Page::Plugins => IconName::Puzzle,
            Page::Usage => IconName::ChartColumn,
            Page::Context => IconName::Layers,
            Page::Routing => IconName::Route,
            Page::Settings => IconName::Settings,
        }
    }

    fn title(self) -> SharedString {
        match self {
            Page::Providers => t!("console.page.providers"),
            Page::Agents => t!("console.page.agents"),
            Page::Plugins => t!("console.page.plugins"),
            Page::Usage => t!("console.page.usage"),
            Page::Context => t!("console.page.context"),
            Page::Routing => t!("console.page.routing"),
            Page::Settings => t!("console.page.settings"),
        }
        .into()
    }
}

struct ConsoleWindow {
    handle: AnyWindowHandle,
}

impl Global for ConsoleWindow {}

gpui_kit::actions!(
    codex_mixin,
    [
        CloseWindow,
        Minimize,
        Zoom,
        Hide,
        HideOthers,
        ShowAll,
        Quit,
        OpenSettings
    ]
);

/// Installs the app menu, the standard window shortcuts and the Dock
/// presence that follows the console: the app joins the Dock and Command-Tab
/// while the console is open and returns to the menu bar when it closes.
pub fn init(cx: &mut App) {
    // Command on macOS, Control elsewhere.
    let (close, quit, settings) = if cfg!(target_os = "macos") {
        ("cmd-w", "cmd-q", "cmd-,")
    } else {
        ("ctrl-w", "ctrl-q", "ctrl-,")
    };
    cx.bind_keys([
        KeyBinding::new(close, CloseWindow, None),
        KeyBinding::new(quit, Quit, None),
        KeyBinding::new(settings, OpenSettings, None),
    ]);
    if cfg!(target_os = "macos") {
        cx.bind_keys([
            KeyBinding::new("cmd-m", Minimize, None),
            KeyBinding::new("cmd-h", Hide, None),
            KeyBinding::new("alt-cmd-h", HideOthers, None),
        ]);
    }
    cx.on_action(|_: &CloseWindow, cx| {
        let active = cx.active_window();
        // A menu or keyboard action may be dispatching inside the window.
        cx.defer(move |cx| {
            let console = cx
                .try_global::<ConsoleWindow>()
                .map(|console| console.handle);
            if let Some(handle) = active.filter(|handle| Some(*handle) != console) {
                crate::panel::close_window(handle, cx);
            } else {
                close_console(cx);
            }
        });
    });
    cx.on_action(|_: &Minimize, cx| {
        if let Some(handle) = cx.active_window() {
            let _ = handle.update(cx, |_, window, _| window.minimize_window());
        }
    });
    cx.on_action(|_: &Zoom, cx| {
        if let Some(handle) = cx.active_window() {
            let _ = handle.update(cx, |_, window, _| window.zoom_window());
        }
    });
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &OpenSettings, cx| Console::open(Some(Page::Settings), cx));
    cx.on_window_closed(|cx, _| {
        let open = cx
            .try_global::<ConsoleWindow>()
            .is_some_and(|console| cx.windows().contains(&console.handle));
        if !open && cx.has_global::<ConsoleWindow>() {
            cx.remove_global::<ConsoleWindow>();
            cx.set_activation_policy(ActivationPolicy::Accessory);
        }
    })
    .detach();
    cx.set_menus([
        Menu::new("Codex Mixin").items([
            MenuItem::action(t!("menu.settings"), OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu(t!("menu.services"), SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action(t!("menu.hide"), Hide),
            MenuItem::action(t!("menu.hide_others"), HideOthers),
            MenuItem::action(t!("menu.show_all"), ShowAll),
            MenuItem::separator(),
            MenuItem::action(t!("menu.quit"), Quit),
        ]),
        Menu::new(t!("menu.edit")).items([
            MenuItem::os_action(t!("menu.undo"), input::Undo, OsAction::Undo),
            MenuItem::os_action(t!("menu.redo"), input::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action(t!("menu.cut"), input::Cut, OsAction::Cut),
            MenuItem::os_action(t!("menu.copy"), input::Copy, OsAction::Copy),
            MenuItem::os_action(t!("menu.paste"), input::Paste, OsAction::Paste),
            MenuItem::os_action(t!("menu.select_all"), input::SelectAll, OsAction::SelectAll),
        ]),
        Menu::new(t!("menu.window")).items([
            MenuItem::action(t!("menu.minimize"), Minimize),
            MenuItem::action(t!("menu.zoom"), Zoom),
            MenuItem::separator(),
            MenuItem::action(t!("menu.close"), CloseWindow),
        ]),
    ]);
}

fn close_console(cx: &mut App) {
    let Some(console) = cx.try_global::<ConsoleWindow>() else {
        return;
    };
    let handle = console.handle;
    // Closing releases the GPUI window, its Metal layer and surfaces, and
    // every page entity it retained. `on_window_closed` removes the global
    // and returns the app to the menu bar.
    let _ = handle.update(cx, |_, window, _| window.remove_window());
}

pub struct Console {
    page: Page,
    logo_spin: u64,
    providers: Entity<ProvidersPage>,
    agents: Option<Entity<AgentsPage>>,
    plugins: Option<Entity<PluginsPage>>,
    usage: Option<Entity<UsagePage>>,
    context: Option<Entity<ContextPage>>,
    routing: Option<Entity<RoutingPage>>,
    settings: Option<Entity<SettingsPage>>,
    provider_poll: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Console {
    /// Whether no window is open, so restarting the app loses no visible or
    /// draft state. Closing the console now tears its window down instead of
    /// hiding it, so an empty window list is the only background state.
    #[cfg(target_os = "macos")]
    pub fn can_restart_in_background(cx: &App) -> bool {
        cx.windows().is_empty()
    }

    /// Focuses a specific provider on the Providers page.
    pub fn open_provider(provider_id: String, cx: &mut App) {
        Self::open(Some(Page::Providers), cx);
        if let Some(handle) = cx.try_global::<ConsoleWindow>().map(|window| window.handle)
            && cx.windows().contains(&handle)
        {
            let _ = handle.update(cx, |root, window, cx| {
                if let Ok(root) = root.downcast::<gpui_kit::base::Root>()
                    && let Ok(console) = root.read(cx).view().clone().downcast::<Console>()
                {
                    console.update(cx, |console, cx| {
                        console.select(Page::Providers, window, cx);
                        console.providers.update(cx, |providers, cx| {
                            providers.focus_provider(provider_id.clone(), window, cx);
                        });
                    });
                }
            });
        }
    }

    /// Opens an installed plugin's details in the console.
    pub fn open_plugin(plugin_id: String, cx: &mut App) {
        Self::open(Some(Page::Plugins), cx);
        if let Some(handle) = cx.try_global::<ConsoleWindow>().map(|window| window.handle)
            && cx.windows().contains(&handle)
        {
            let _ = handle.update(cx, |root, window, cx| {
                if let Ok(root) = root.downcast::<gpui_kit::base::Root>()
                    && let Ok(console) = root.read(cx).view().clone().downcast::<Console>()
                {
                    console.update(cx, |console, cx| {
                        console.select(Page::Plugins, window, cx);
                        if let Some(plugins) = &console.plugins {
                            plugins.update(cx, |plugins, cx| {
                                plugins.open_detail(&plugin_id, window, cx);
                            });
                        }
                    });
                }
            });
        }
    }

    /// Shows the console, reusing the open window.
    pub fn open(page: Option<Page>, cx: &mut App) {
        // The console is a regular window: it gets a Dock icon, Command-Tab
        // and the app menu with its shortcuts.
        cx.set_activation_policy(ActivationPolicy::Regular);
        if let Some(handle) = cx.try_global::<ConsoleWindow>().map(|window| window.handle)
            && cx.windows().contains(&handle)
        {
            let _ = handle.update(cx, |root, window, cx| {
                window.activate_window();
                if let Ok(root) = root.downcast::<gpui_kit::base::Root>()
                    && let Ok(console) = root.read(cx).view().clone().downcast::<Console>()
                {
                    console.update(cx, |console, cx| {
                        let page = page.unwrap_or(console.page);
                        if page == console.page {
                            console.logo_spin += 1;
                        }
                        console.select(page, window, cx);
                    });
                }
            });
            cx.activate(true);
            return;
        }
        let bounds = Bounds::centered(None, size(px(1200.0), px(760.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(920.0), px(600.0))),
            app_id: Some("com.edward.codex-mixin".into()),
            // The translucent sidebar shows the desktop through the
            // behind-window blur.
            window_background: if *theme::FROSTED {
                WindowBackgroundAppearance::Blurred
            } else {
                WindowBackgroundAppearance::Opaque
            },
            ..TitleBar::window_options()
        };
        let opened = gpui_kit::open_window(options, cx, |window, cx| {
            theme::follow_system_appearance(window, cx);
            window.set_window_title(&t!("console.window_title"));
            cx.new(|cx| Console::new(page.unwrap_or(Page::Providers), window, cx))
        });
        match opened {
            Ok((handle, _)) => {
                cx.set_global(ConsoleWindow { handle });
                cx.activate(true);
            }
            Err(error) => {
                eprintln!("cannot open the console window: {error:#}");
                cx.set_activation_policy(ActivationPolicy::Accessory);
            }
        }
    }

    fn new(page: Page, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = Store::global(cx);
        let subscription = cx.subscribe_in(&store, window, |_, _, event, window, cx| {
            let StoreEvent::ChangeFinished { label, result } = event;
            // Only the focused window reports, so the tray panel and the
            // console never show the same outcome twice.
            if !window.is_window_active() {
                return;
            }
            let notification = match result {
                Ok(_) => Notification::success(t!("notice.done", label = label)),
                Err(error) if error.committed == Some(true) => Notification::warning(t!(
                    "notice.saved_with_error",
                    label = label,
                    error = error.message
                )),
                Err(error) => {
                    Notification::error(t!("notice.failed", label = label, error = error.message))
                }
            };
            window.push_notification(notification, cx);
        });
        // The sidebar footer shows the gateway state.
        let status = cx.observe(&store, |_, _, cx| cx.notify());
        let providers = cx.new(|cx| ProvidersPage::new(window, cx));
        let mut console = Self {
            page: Page::Providers,
            logo_spin: 0,
            providers,
            agents: None,
            plugins: None,
            usage: None,
            context: None,
            routing: None,
            settings: None,
            provider_poll: None,
            _subscriptions: vec![subscription, status],
        };
        console.select(page, window, cx);
        console
    }

    pub fn select(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if page != self.page {
            self.logo_spin += 1;
        }
        self.page = page;
        match page {
            Page::Providers => {
                if self.provider_poll.is_none() {
                    let store = Store::global(cx);
                    self.provider_poll = Some(cx.spawn(async move |_, cx| {
                        loop {
                            store.update(cx, |store, cx| {
                                if !store.providers.loading {
                                    store.refresh_providers(cx);
                                }
                            });
                            cx.background_executor().timer(PROVIDER_POLL_INTERVAL).await;
                        }
                    }));
                }
            }
            Page::Agents => {
                self.agents
                    .get_or_insert_with(|| cx.new(|cx| AgentsPage::new(window, cx)));
            }
            Page::Plugins => match &self.plugins {
                Some(plugins) => plugins.update(cx, |page, cx| page.reload_status(cx)),
                None => self.plugins = Some(cx.new(|cx| PluginsPage::new(window, cx))),
            },
            Page::Usage => {
                self.usage
                    .get_or_insert_with(|| cx.new(|cx| UsagePage::new(window, cx)));
            }
            Page::Context => {
                self.context
                    .get_or_insert_with(|| cx.new(|cx| ContextPage::new(window, cx)));
            }
            Page::Routing => {
                self.routing
                    .get_or_insert_with(|| cx.new(|cx| RoutingPage::new(window, cx)));
            }
            Page::Settings => {
                self.settings
                    .get_or_insert_with(|| cx.new(|cx| SettingsPage::new(window, cx)));
            }
        }
        if page != Page::Providers {
            self.provider_poll = None;
        }
        // The Turn view follows the ledger only while it is on screen.
        if let Some(usage) = &self.usage {
            usage.update(cx, |usage, cx| usage.set_active(page == Page::Usage, cx));
        }
        if let Some(context) = &self.context {
            context.update(cx, |context, cx| {
                context.set_active(page == Page::Context, cx)
            });
        }
        self.release_inactive(page, cx);
        window.set_window_title(&format!(
            "{} \u{00b7} {}",
            t!("console.window_title"),
            page.title()
        ));
        cx.notify();
    }

    /// Drops pages that are off screen. They rebuild from the store when
    /// reopened; routing alone keeps a page with unsaved draft edits so the
    /// user does not lose them by navigating away.
    fn release_inactive(&mut self, current: Page, cx: &App) {
        if current != Page::Agents {
            self.agents = None;
        }
        if current != Page::Plugins {
            self.plugins = None;
        }
        if current != Page::Usage {
            self.usage = None;
        }
        if current != Page::Context {
            self.context = None;
        }
        if current != Page::Settings {
            self.settings = None;
        }
        if current != Page::Routing
            && !self
                .routing
                .as_ref()
                .is_some_and(|page| page.read(cx).has_draft())
        {
            self.routing = None;
        }
    }

    fn page_view(&self) -> AnyElement {
        match self.page {
            Page::Providers => self.providers.clone().into_any_element(),
            Page::Agents => self
                .agents
                .clone()
                .map_or_else(empty, IntoElement::into_any_element),
            Page::Plugins => self
                .plugins
                .clone()
                .map_or_else(empty, IntoElement::into_any_element),
            Page::Usage => self
                .usage
                .clone()
                .map_or_else(empty, IntoElement::into_any_element),
            Page::Context => self
                .context
                .clone()
                .map_or_else(empty, IntoElement::into_any_element),
            Page::Routing => self
                .routing
                .clone()
                .map_or_else(empty, IntoElement::into_any_element),
            Page::Settings => self
                .settings
                .clone()
                .map_or_else(empty, IntoElement::into_any_element),
        }
    }
}

fn empty() -> AnyElement {
    div().into_any_element()
}

impl Console {
    fn render_sidebar(
        &self,
        selected: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors;
        let position = transition(
            "console-navigation",
            selected as f32,
            theme::move_transition(),
            window,
            cx,
        );
        let indicator = div()
            .absolute()
            .left_0()
            .right_0()
            .top(px(position * NAV_STEP))
            .h(px(NAV_ITEM_HEIGHT))
            .rounded_md()
            .bg(colors.sidebar_accent)
            .border_1()
            .border_color(colors.sidebar_border)
            .shadow_xs()
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top(px(5.0))
                    .bottom(px(5.0))
                    .w(px(2.5))
                    .rounded_r(px(2.0))
                    .bg(colors.primary),
            );
        let store_ref = Store::global(cx).read(cx);
        let service = &store_ref.service;
        let running = service
            .value
            .as_ref()
            .is_some_and(|status| status.is_running());
        let provider_counts = store_ref.providers.value.as_ref().and_then(|list| {
            let total = list.providers.iter().filter(|p| p.enabled).count();
            (total > 0).then(|| {
                let healthy = list
                    .providers
                    .iter()
                    .filter(|p| p.enabled && p.is_healthy())
                    .count();
                format!("{healthy}/{total}")
            })
        });
        let running_opacity = transition(
            "gateway-status",
            if running { 1.0 } else { 0.0 },
            theme::move_transition(),
            window,
            cx,
        );
        let items = PAGES.iter().enumerate().map(|(index, page)| {
            let active = index == selected;
            let page = *page;
            h_flex()
                .id(SharedString::from(format!("console-nav-{index}")))
                .relative()
                .h(px(NAV_ITEM_HEIGHT))
                .px_2p5()
                .gap_2p5()
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .text_color(if active {
                    colors.sidebar_accent_foreground
                } else {
                    colors.sidebar_foreground
                })
                .when(active, |item| item.font_medium())
                .when(!active, |item| {
                    item.hover(|style| style.bg(colors.sidebar_accent.opacity(0.55)))
                })
                .child(Icon::new(page.icon()).size_4().text_color(if active {
                    colors.primary
                } else {
                    colors.muted_foreground
                }))
                .child(page.title())
                .on_click(
                    cx.listener(move |console, _, window, cx| console.select(page, window, cx)),
                )
        });
        let service = &Store::global(cx).read(cx).service;
        let status = service.value.as_ref();
        let full_endpoint = status.and_then(|status| status.endpoint.clone());
        let endpoint = full_endpoint.as_ref().map(|endpoint| {
            endpoint
                .trim_start_matches("http://")
                .trim_end_matches("/v1")
                .to_owned()
        });
        let status_label = if service.error.is_some() {
            t!("panel.status_unknown")
        } else if status.is_none() {
            t!("console.gateway_unknown")
        } else if running {
            t!("console.gateway_running")
        } else if status.is_some_and(|status| !status.configured) {
            t!("panel.waiting_config")
        } else if status.is_some_and(|status| status.gateway.as_deref() == Some("unresponsive")) {
            t!("panel.unresponsive")
        } else {
            t!("console.gateway_stopped")
        };
        let mono = cx.theme().mono_font_family.clone();
        v_flex()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_none()
            .pt(TITLE_BAR_HEIGHT)
            .px_3()
            .pb_3()
            .child(
                h_flex()
                    .id("console-brand")
                    .px_1p5()
                    .pt_1()
                    .pb_4()
                    .gap_2p5()
                    .items_center()
                    .cursor_pointer()
                    .on_click(cx.listener(|console, _, _, cx| {
                        console.logo_spin += 1;
                        cx.notify();
                    }))
                    .child(windmill::mark(
                        px(28.0),
                        (!cx.reduce_motion()).then(|| ("console-windmill", self.logo_spin).into()),
                    ))
                    .child(
                        v_flex()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .line_height(px(16.0))
                                    .text_color(colors.foreground)
                                    .truncate()
                                    .child("Codex Mixin"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .line_height(px(13.0))
                                    .font_family(mono.clone())
                                    .text_color(colors.muted_foreground)
                                    .child(format!("v{APP_VERSION}")),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .relative()
                    .gap(px(NAV_STEP - NAV_ITEM_HEIGHT))
                    .child(indicator)
                    .children(items),
            )
            .child(div().flex_1())
            .child(
                v_flex()
                    .rounded(px(10.0))
                    .overflow_hidden()
                    .bg(colors.group_box.opacity(0.86))
                    .border_1()
                    .border_color(colors.sidebar_border)
                    .shadow_xs()
                    .child(
                        div().w_full().h(px(2.0)).bg(colors.sidebar_border).child(
                            div()
                                .size_full()
                                .opacity(running_opacity)
                                .bg(theme::prism_beam(cx)),
                        ),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .px_3()
                            .py_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .text_xs()
                                    .font_medium()
                                    .child(
                                        div()
                                            .relative()
                                            .size_2()
                                            .flex_none()
                                            .child(status_dot(colors.muted_foreground))
                                            .child(
                                                div()
                                                    .absolute()
                                                    .inset_0()
                                                    .opacity(running_opacity)
                                                    .child(status_dot(colors.success)),
                                            ),
                                    )
                                    .child(div().flex_1().min_w_0().truncate().child(status_label))
                                    .when_some(provider_counts, |row, counts| {
                                        row.child(
                                            div()
                                                .flex_none()
                                                .px_1p5()
                                                .py(px(1.0))
                                                .rounded_sm()
                                                .bg(colors.muted)
                                                .font_family(mono.clone())
                                                .text_size(px(10.5))
                                                .text_color(colors.muted_foreground)
                                                .child(counts),
                                        )
                                    }),
                            )
                            .when_some(
                                endpoint.zip(full_endpoint),
                                |footer, (short_endpoint, copy_url)| {
                                    footer.child(
                                        h_flex()
                                            .id("signal-pod-endpoint")
                                            .group("signal-endpoint")
                                            .pl_4()
                                            .gap_1p5()
                                            .items_center()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .text_xs()
                                            .font_family(mono)
                                            .text_color(colors.muted_foreground)
                                            .hover(|style| style.text_color(colors.foreground))
                                            .on_click(move |_, window, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_url.clone(),
                                                ));
                                                window.push_notification(
                                                    Notification::success(t!(
                                                        "settings.endpoint_copied"
                                                    )),
                                                    cx,
                                                );
                                            })
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .child(short_endpoint),
                                            )
                                            .child(
                                                div()
                                                    .opacity(0.0)
                                                    .group_hover("signal-endpoint", |el| {
                                                        el.opacity(0.85)
                                                    })
                                                    .child(
                                                        Icon::new(IconName::Copy)
                                                            .size(px(11.0))
                                                            .text_color(colors.muted_foreground),
                                                    ),
                                            ),
                                    )
                                },
                            ),
                    ),
            )
    }
}

impl Render for Console {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors;
        let selected = PAGES
            .iter()
            .position(|page| *page == self.page)
            .unwrap_or(0);
        let page_id = SharedString::from(format!("console-page-{selected}"));
        let content = div().size_full().child(self.page_view());
        let content = if cx.reduce_motion() {
            content.into_any_element()
        } else {
            content
                .with_animation(
                    page_id,
                    Animation::new(theme::ENTER_DURATION)
                        .with_easing(theme::curve(theme::ENTER_CURVE)),
                    |content, progress| content.opacity(progress).mt(px(6.0 * (1.0 - progress))),
                )
                .into_any_element()
        };
        // The window is the frosted sidebar surface; the page sits on it as an
        // opaque inset sheet with a hairline edge.
        div()
            .relative()
            .size_full()
            .font_features(FontFeatures(std::sync::Arc::new(vec![("tnum".into(), 1)])))
            .bg(colors.sidebar)
            .when(*theme::FROSTED, |surface| {
                surface.bg(colors.sidebar.opacity(theme::FROSTED_TINT))
            })
            .text_color(colors.foreground)
            .child(
                h_flex()
                    .size_full()
                    .child(self.render_sidebar(selected, window, cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .py(px(SHEET_INSET))
                            .pr(px(SHEET_INSET))
                            .child(
                                v_flex()
                                    .size_full()
                                    .rounded_xl()
                                    .overflow_hidden()
                                    .bg(colors.background)
                                    .shadow_sm()
                                    .border_1()
                                    .border_color(colors.border)
                                    .child(div().flex_none().h(px(SHEET_HEADROOM)))
                                    .child(div().flex_1().min_h_0().child(content)),
                            ),
                    ),
            )
            // The title bar spans the window above both columns, so the
            // whole top edge drags the window and keeps the traffic lights.
            .child(
                div().absolute().top_0().left_0().right_0().child(
                    TitleBar::new()
                        .bg(gpui_kit::transparent_black())
                        .border_color(gpui_kit::transparent_black()),
                ),
            )
    }
}
