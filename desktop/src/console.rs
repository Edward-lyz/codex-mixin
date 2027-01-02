//! The console window: a title bar with page navigation. The providers page
//! stays resident; every other page is built on demand and released when the
//! user leaves it, so only the page on screen costs memory.

use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::motion::transition;
use gpui_kit::component::button::Button;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme as _, Icon, StyledExt as _, TITLE_BAR_HEIGHT, TitleBar, WindowExt as _, h_flex,
    input, v_flex,
};
use gpui_kit::{
    ActivationPolicy, Animation, AnimationExt as _, AnyElement, AnyWindowHandle, App,
    AppContext as _, Bounds, ClipboardItem, Context, Entity, Global, InteractiveElement as _,
    IntoElement, KeyBinding, Menu, MenuItem, OsAction, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, SystemMenuType, Task, Window,
    WindowBackgroundAppearance, WindowBounds, WindowOptions, div, prelude::FluentBuilder as _, px,
    size,
};
#[cfg(target_os = "macos")]
use objc2::MainThreadMarker;
#[cfg(target_os = "macos")]
use objc2_app_kit::NSApplication;
use rust_i18n::t;

use crate::pages::{
    agents::AgentsPage, connection::open_pairing_link, context::ContextPage, plugins::PluginsPage,
    providers::ProvidersPage, routing::RoutingPage, settings::SettingsPage, sharing::SharingPage,
    usage::UsagePage,
};
use crate::store::{Store, StoreEvent};
use crate::theme;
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
    Sharing,
    Settings,
}

const PAGES: [Page; 8] = [
    Page::Providers,
    Page::Agents,
    Page::Usage,
    Page::Plugins,
    Page::Routing,
    Page::Context,
    Page::Sharing,
    Page::Settings,
];

pub(crate) const SIDEBAR_WIDTH: f32 = 212.0;
const PROVIDER_POLL_INTERVAL: Duration = Duration::from_secs(5);
// The measured 10 s grace period covers quick reopens without keeping the
// console's Metal surfaces resident for a whole tray session.
#[cfg(target_os = "macos")]
const CONSOLE_REUSE_INTERVAL: Duration = Duration::from_secs(10);
// Keep the sliding highlight aligned with the rows across the section break.
const NAV_ITEM_HEIGHT: f32 = 34.0;
const NAV_STEP: f32 = NAV_ITEM_HEIGHT + 2.0;
// Give each of the two hairline dividers breathing room without section labels.
const NAV_SECTION_HEIGHT: f32 = 16.0;

impl Page {
    fn icon(self) -> IconName {
        match self {
            Page::Providers => IconName::Server,
            Page::Agents => IconName::Bot,
            Page::Plugins => IconName::Puzzle,
            Page::Usage => IconName::ChartColumn,
            Page::Context => IconName::Layers,
            Page::Routing => IconName::Route,
            Page::Sharing => IconName::Share2,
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
            Page::Sharing => t!("console.page.sharing"),
            Page::Settings => t!("console.page.settings"),
        }
        .into()
    }
}

struct ConsoleWindow {
    handle: AnyWindowHandle,
    #[cfg(target_os = "macos")]
    reclaim: Option<Task<()>>,
}

impl Global for ConsoleWindow {}

struct OpeningConsole(Option<Page>);
impl Global for OpeningConsole {}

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
        crate::panel::cleanup_closed(cx);
        let open = cx
            .try_global::<ConsoleWindow>()
            .is_some_and(|console| cx.windows().contains(&console.handle));
        if !open && cx.has_global::<ConsoleWindow>() {
            cx.remove_global::<ConsoleWindow>();
            cx.set_activation_policy(ActivationPolicy::Accessory);
        }
    })
    .detach();
    install_menus(cx);
}

fn install_menus(cx: &mut App) {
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
    #[cfg(target_os = "macos")]
    if !Store::global(cx).read(cx).preview()
        && let Some(marker) = MainThreadMarker::new()
        && let Ok(title) = handle.update(cx, |_, window, _| window.window_title())
        && let Some(native) = NSApplication::sharedApplication(marker)
            .windows()
            .iter()
            .find(|window| window.isVisible() && window.title().to_string() == title)
    {
        native.orderOut(None);
        cx.set_activation_policy(ActivationPolicy::Accessory);
        let _ = handle.update(cx, |root, _, cx| {
            if let Ok(root) = root.downcast::<gpui_kit::base::Root>()
                && let Ok(view) = root.read(cx).view().clone().downcast::<Console>()
            {
                view.update(cx, |console, cx| {
                    console.provider_poll = None;
                    if let Some(usage) = &console.usage {
                        usage.update(cx, |page, cx| page.set_active(false, cx));
                    }
                    if let Some(context) = &console.context {
                        context.update(cx, |page, cx| page.set_active(false, cx));
                    }
                });
            }
        });
        cx.global_mut::<ConsoleWindow>().reclaim = Some(cx.spawn(async move |cx| {
            cx.background_executor().timer(CONSOLE_REUSE_INTERVAL).await;
            cx.update(move |cx| {
                if !native.isVisible() && !native.isMiniaturized() {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            });
        }));
        return;
    }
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
    sharing: Option<Entity<SharingPage>>,
    settings: Option<Entity<SettingsPage>>,
    provider_poll: Option<Task<()>>,
    /// The clipboard has not been checked since the window last took focus.
    check_clipboard: bool,
    _subscriptions: Vec<Subscription>,
}

impl Console {
    /// Wait for pending opens and the console reuse interval before restarting.
    #[cfg(target_os = "macos")]
    pub fn can_restart_in_background(cx: &App) -> bool {
        !cx.has_global::<OpeningConsole>() && cx.windows().is_empty()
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

    /// Redraws the open console after a language preference changes.
    pub fn refresh_language(cx: &mut App) {
        install_menus(cx);
        crate::tray::refresh_language(cx);
        let Some(handle) = cx.try_global::<ConsoleWindow>().map(|window| window.handle) else {
            return;
        };
        if let Err(error) = handle.update(cx, |root, _, cx| {
            let Ok(root) = root.downcast::<gpui_kit::base::Root>() else {
                return;
            };
            let Ok(view) = root.read(cx).view().clone().downcast::<Console>() else {
                return;
            };
            view.update(cx, |_, cx| cx.notify());
        }) {
            eprintln!("cannot refresh the console after language change: {error:#}");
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
        let page = if Store::global(cx).read(cx).preview() {
            Some(Page::Usage)
        } else {
            page
        };
        // The console is a regular window: it gets a Dock icon, Command-Tab
        // and the app menu with its shortcuts.
        cx.set_activation_policy(ActivationPolicy::Regular);
        if cx.has_global::<OpeningConsole>() {
            if page.is_some() {
                cx.global_mut::<OpeningConsole>().0 = page;
            }
            return;
        }
        if let Some(handle) = cx.try_global::<ConsoleWindow>().map(|window| window.handle)
            && cx.windows().contains(&handle)
        {
            #[cfg(target_os = "macos")]
            {
                // Dropping a GPUI task cancels the previous close deadline.
                cx.global_mut::<ConsoleWindow>().reclaim = None;
            }
            let _ = handle.update(cx, |root, window, cx| {
                window.refresh();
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
            // On macOS, let `Window::new` install the AccessKit subclassing
            // adapter before the window is shown or observed by AppKit KVO.
            show: !cfg!(target_os = "macos"),
            // The translucent sidebar shows the desktop through the
            // behind-window blur.
            window_background: if *theme::FROSTED {
                WindowBackgroundAppearance::Blurred
            } else {
                WindowBackgroundAppearance::Opaque
            },
            ..TitleBar::window_options()
        };
        cx.set_global(OpeningConsole(page));
        let opened = gpui_kit::open_window(options, cx, move |window, cx| {
            theme::follow_system_appearance(window, cx);
            window.set_window_title(&t!("console.window_title"));
            #[cfg(target_os = "macos")]
            if !Store::global(cx).read(cx).preview() {
                window.on_window_should_close(cx, |window, cx| {
                    let handle = window.window_handle();
                    cx.defer(move |cx| {
                        if cx
                            .try_global::<ConsoleWindow>()
                            .is_some_and(|w| w.handle == handle)
                        {
                            close_console(cx);
                        }
                    });
                    false
                });
            }
            cx.new(|cx| Console::new(page.unwrap_or(Page::Providers), window, cx))
        });
        cx.spawn(async move |cx| {
            let result = opened.await;
            cx.update(move |cx| {
                let requested = cx.remove_global::<OpeningConsole>().0;
                match result {
                    Ok((handle, _)) => {
                        cx.set_global(ConsoleWindow {
                            handle,
                            #[cfg(target_os = "macos")]
                            reclaim: None,
                        });
                        if requested != page {
                            Self::open(requested, cx);
                            return;
                        }
                        #[cfg(target_os = "macos")]
                        {
                            let _ = handle.update(cx, |_, window, _| {
                                window.refresh();
                                window.activate_window();
                            });
                            // Activate the app after `activate_window` orders the
                            // console front on the foreground executor, so macOS sees a
                            // visible regular window when taking focus.
                            cx.spawn(async move |cx| {
                                cx.update(|cx| {
                                    if cx.try_global::<ConsoleWindow>().is_some_and(|console| {
                                        console.handle == handle && console.reclaim.is_none()
                                    }) {
                                        cx.activate(true);
                                    }
                                });
                            })
                            .detach();
                        }
                        #[cfg(not(target_os = "macos"))]
                        cx.activate(true);
                    }
                    Err(error) => {
                        eprintln!("cannot open the console window: {error:#}");
                        cx.set_activation_policy(ActivationPolicy::Accessory);
                    }
                }
            });
        })
        .detach();
    }

    fn new(page: Page, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = Store::global(cx);
        let subscription = cx.subscribe_in(&store, window, |_, _, event, window, cx| {
            let StoreEvent::ChangeFinished { label, result }: &StoreEvent = event;
            // Only the focused window reports, so the tray panel and the
            // console never show the same outcome twice.
            if !window.is_window_active() {
                return;
            }
            let notification = match result {
                Ok(_) => Notification::success(t!("notice.done", label = label)),
                Err(error) => {
                    let text = error
                        .report
                        .as_ref()
                        .map_or(&error.message, |report| &report.summary);
                    let notification = if error.committed == Some(true) {
                        Notification::warning(t!(
                            "notice.saved_with_error",
                            label = label,
                            error = text
                        ))
                    } else {
                        Notification::error(t!("notice.failed", label = label, error = text))
                    };
                    match &error.report {
                        Some(report) => {
                            let detail = report.detail.clone();
                            notification.action(move |_, _, _| {
                                let detail = detail.clone();
                                Button::new("copy-error-details")
                                    .label(t!("error.copy_details"))
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            detail.clone(),
                                        ));
                                    })
                            })
                        }
                        None => notification,
                    }
                }
            };
            window.push_notification(notification, cx);
        });
        // The sidebar footer shows the gateway state.
        let status = cx.observe_in(&store, window, |console, _, window, cx| {
            console.offer_pairing_link(window, cx);
            cx.notify();
        });
        let activation = cx.observe_window_activation(window, |console, window, cx| {
            console.check_clipboard = window.is_window_active();
            console.offer_pairing_link(window, cx);
        });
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
            sharing: None,
            settings: None,
            provider_poll: None,
            check_clipboard: true,
            _subscriptions: vec![subscription, status, activation],
        };
        console.select(page, window, cx);
        console
    }

    /// Offers a pairing link the user copied before switching to this window.
    /// Waits for the preset catalog and for any open dialog to close.
    fn offer_pairing_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = Store::global(cx).read(cx);
        if !self.check_clipboard
            || !window.is_window_active()
            || store.preview()
            || store.interface.value.is_none()
            || window.has_active_dialog(cx)
        {
            return;
        }
        self.check_clipboard = false;
        // Opening a dialog updates the window root, which may be notifying us.
        window.defer(cx, |window, cx| {
            if let Some(link) = crate::invitation::take_from_clipboard(cx) {
                open_pairing_link(link, window, cx);
            }
        });
    }

    pub fn select(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if page != Page::Usage && Store::global(cx).read(cx).preview() {
            return;
        }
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
                let turns_first = Store::global(cx).read(cx).preview();
                self.usage
                    .get_or_insert_with(|| cx.new(|cx| UsagePage::new(turns_first, window, cx)));
            }
            Page::Context => {
                self.context
                    .get_or_insert_with(|| cx.new(|cx| ContextPage::new(window, cx)));
            }
            Page::Routing => {
                self.routing
                    .get_or_insert_with(|| cx.new(|cx| RoutingPage::new(window, cx)));
            }
            Page::Sharing => {
                self.sharing
                    .get_or_insert_with(|| cx.new(|cx| SharingPage::new(window, cx)));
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
        let title = if Store::global(cx).read(cx).preview() {
            t!("usage.preview")
        } else {
            format!("{} \u{b7} {}", t!("console.window_title"), page.title()).into()
        };
        window.set_window_title(&title);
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
        if current != Page::Sharing {
            self.sharing = None;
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
            Page::Sharing => self
                .sharing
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
        let breaks = [Page::Plugins, Page::Settings];
        let offset = PAGES[..=selected]
            .iter()
            .filter(|page| breaks.contains(page))
            .count() as f32
            * NAV_SECTION_HEIGHT;
        let position = transition(
            "console-navigation",
            selected as f32 * NAV_STEP + offset,
            theme::move_transition(),
            window,
            cx,
        );
        let indicator = div()
            .absolute()
            .left_0()
            .right_0()
            .top(px(position))
            .h(px(NAV_ITEM_HEIGHT))
            .rounded(cx.theme().radius)
            .bg(colors.sidebar_accent);
        let service = &Store::global(cx).read(cx).service;
        let preview = Store::global(cx).read(cx).preview();
        let running = service
            .value
            .as_ref()
            .is_some_and(|status| status.is_running());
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
            let available = !preview || page == Page::Usage;
            v_flex()
                .when(breaks.contains(&page), |group| {
                    group.child(
                        v_flex()
                            .h(px(NAV_SECTION_HEIGHT))
                            .justify_center()
                            .mx_2p5()
                            .child(div().h_px().bg(colors.sidebar_border)),
                    )
                })
                .child(
                    h_flex()
                        .id(SharedString::from(format!("console-nav-{index}")))
                        .relative()
                        .h(px(NAV_ITEM_HEIGHT))
                        .px_2p5()
                        .gap_2p5()
                        .rounded(cx.theme().radius)
                        .text_sm()
                        .when(available, |item| item.cursor_pointer())
                        .text_color(if active {
                            colors.sidebar_accent_foreground
                        } else {
                            colors.sidebar_foreground
                        })
                        .when(active, |item| item.font_semibold())
                        .when(!active && available, |item| {
                            item.hover(|style| style.bg(colors.sidebar_accent.opacity(0.5)))
                        })
                        .when(!available, |item| item.opacity(0.45))
                        .child(Icon::new(page.icon()).size_4().text_color(if active {
                            colors.sidebar_accent_foreground
                        } else {
                            colors.muted_foreground
                        }))
                        .child(page.title())
                        .when(available, |item| {
                            item.on_click(cx.listener(move |console, _, window, cx| {
                                console.select(page, window, cx)
                            }))
                        }),
                )
        });
        let service = &Store::global(cx).read(cx).service;
        let status = service.value.as_ref();
        let endpoint = status
            .as_ref()
            .and_then(|status| status.endpoint.clone())
            .map(|endpoint| {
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
        v_flex()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_none()
            .pt(TITLE_BAR_HEIGHT)
            .px_2()
            .pb_3()
            .border_r_1()
            .border_color(colors.sidebar_border)
            .child(
                h_flex()
                    .px_2()
                    .pt_2()
                    .pb_6()
                    .gap_2()
                    .font_semibold()
                    .child(windmill::mark(
                        px(24.0),
                        (!cx.reduce_motion()).then(|| ("console-windmill", self.logo_spin).into()),
                    ))
                    .child(t!("console.brand")),
            )
            .child(
                v_flex()
                    .relative()
                    .child(indicator)
                    .gap(px(NAV_STEP - NAV_ITEM_HEIGHT))
                    .children(items),
            )
            .child(div().flex_1())
            .child(
                v_flex()
                    .gap_1()
                    .mx_2p5()
                    .pt_3()
                    .pb_1()
                    .border_t_1()
                    .border_color(colors.sidebar_border)
                    .text_color(colors.sidebar_foreground)
                    .child(
                        h_flex()
                            .gap_2()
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
                            .child(div().truncate().child(status_label)),
                    )
                    .when_some(endpoint, |footer, endpoint| {
                        footer.child(
                            div()
                                .pl_4()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(colors.muted_foreground)
                                .truncate()
                                .child(endpoint),
                        )
                    }),
            )
    }
}

impl Render for Console {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Closing a dialog redraws the window without notifying the console.
        if self.check_clipboard && window.is_window_active() {
            cx.defer_in(window, Self::offer_pairing_link);
        }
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
        // Only the sidebar lets the window material show through.
        div()
            .relative()
            .size_full()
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
                            .overflow_hidden()
                            .bg(colors.background)
                            .pt(TITLE_BAR_HEIGHT)
                            .child(div().flex_1().min_h_0().child(content)),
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
