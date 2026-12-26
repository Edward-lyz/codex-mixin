//! The menu bar (macOS), notification area (Windows) or StatusNotifierItem
//! (Linux) icon. A left click toggles the status panel; the context menu
//! offers settings and quit.

use gpui_kit::{App, Global, Pixels, Point, point, px};
use rust_i18n::t;
use tray_icon::dpi::PhysicalPosition;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::console::{Console, Page};
use crate::model::ServiceStatus;
use crate::panel;
use crate::quota_card::{format_currency_amount, format_quota_percent};
use crate::store::Store;

#[cfg(target_os = "macos")]
const ICON_PIXELS: u32 = 44;
#[cfg(not(target_os = "macos"))]
const ICON_PIXELS: u32 = 32;

const OPEN_SETTINGS: &str = "open-settings";
const QUIT: &str = "quit";
const PIN_FILE: &str = "tray-quota.json";

struct Tray {
    icon: TrayIcon,
    running: Option<bool>,
    title: Option<String>,
    tooltip: String,
}

impl Global for Tray {}

enum TrayInput {
    Clicked(tray_icon::Rect, PhysicalPosition<f64>),
    Menu(String),
}

pub fn install(cx: &mut App) {
    let menu = Menu::new();
    let open = MenuItem::with_id(OPEN_SETTINGS, rust_i18n::t!("panel.settings"), true, None);
    let quit = MenuItem::with_id(QUIT, rust_i18n::t!("tray.quit"), true, None);
    let built = menu
        .append_items(&[&open, &PredefinedMenuItem::separator(), &quit])
        .map_err(anyhow::Error::from)
        .and_then(|_| {
            let icon = render_icon(false, None)?;
            TrayIconBuilder::new()
                .with_icon(icon)
                .with_tooltip("Codex Mixin")
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .build()
                .map_err(anyhow::Error::from)
        });
    let icon = match built {
        Ok(icon) => icon,
        Err(error) => {
            eprintln!("cannot create the tray icon: {error:#}");
            return;
        }
    };
    cx.set_global(Tray {
        icon,
        running: None,
        title: None,
        tooltip: String::new(),
    });

    // Tray callbacks arrive on the platform thread; forward them to GPUI's
    // foreground executor through a channel.
    let (sender, receiver) = smol::channel::unbounded::<TrayInput>();
    let click_sender = sender.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            rect,
            position,
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            let _ = click_sender.try_send(TrayInput::Clicked(rect, position));
        }
    }));
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let _ = sender.try_send(TrayInput::Menu(event.id.0));
    }));
    cx.spawn(async move |cx| {
        while let Ok(input) = receiver.recv().await {
            cx.update(|cx| match input {
                TrayInput::Clicked(rect, position) => panel::toggle(anchor(rect, position, cx), cx),
                TrayInput::Menu(id) if id == OPEN_SETTINGS => {
                    Console::open(Some(Page::Settings), cx)
                }
                TrayInput::Menu(id) if id == QUIT => cx.quit(),
                TrayInput::Menu(_) => {}
            });
        }
    })
    .detach();

    let store = Store::global(cx);
    // This is a shell preference, separate from the CLI's configuration.
    let directory = dirs::config_local_dir().map(|dir| dir.join("Codex Mixin"));
    let mut saved = None;
    if let Some(dir) = &directory {
        match std::fs::read(dir.join(PIN_FILE)) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(selection) => saved = selection,
                Err(error) => eprintln!("invalid tray preference: {error}"),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("cannot read tray preference: {error}"),
        }
    }
    store.update(cx, |store, _| store.pinned_quota = saved.clone());
    // Only the latest pending selection matters while a write is in flight.
    let (save, writes) = smol::channel::bounded::<Option<(String, String)>>(1);
    let writer = cx.spawn(async move |cx| {
        while let Ok(selection) = writes.recv().await {
            let directory = directory.clone();
            let value = selection.clone();
            let result = smol::unblock(move || -> anyhow::Result<()> {
                let directory = directory.ok_or_else(|| anyhow::anyhow!("no config directory"))?;
                std::fs::create_dir_all(&directory)?;
                let mut file = tempfile::NamedTempFile::new_in(&directory)?;
                serde_json::to_writer(&mut file, &value)?;
                file.persist(directory.join(PIN_FILE))?;
                Ok(())
            })
            .await;
            if let Err(error) = &result {
                eprintln!("cannot save tray preference: {error:#}");
            }
            cx.update(|cx| {
                Store::global(cx).update(cx, |store, cx| {
                    if store.pinned_quota == selection && store.pin_save_failed != result.is_err() {
                        store.pin_save_failed = result.is_err();
                        cx.notify();
                    }
                })
            });
        }
    });
    let closer = save.clone();
    let mut writer = Some(writer);
    cx.on_app_quit(move |_| {
        closer.close();
        let writer = writer.take();
        async move {
            if let Some(writer) = writer {
                writer.await;
            }
        }
    })
    .detach();
    cx.observe(&store, move |store, cx| {
        let state = store.read(cx);
        if saved != state.pinned_quota {
            saved.clone_from(&state.pinned_quota);
            let _ = save.force_send(saved.clone());
        }
        update_tray(store, cx);
    })
    .detach();
}

fn update_tray(store: gpui_kit::Entity<Store>, cx: &mut App) {
    let store = store.read(cx);
    let running = store
        .service
        .value
        .as_ref()
        .is_some_and(ServiceStatus::is_running);
    let mut tooltip = if running {
        t!("tray.tooltip_running")
    } else {
        t!("tray.tooltip_stopped")
    }
    .into_owned();
    let mut title = None;
    if let Some((id, quota_id)) = &store.pinned_quota {
        let provider = store
            .providers
            .value
            .as_ref()
            .and_then(|list| list.providers.iter().find(|p| p.enabled && &p.id == id));
        let entry = store
            .quotas
            .get(id)
            .filter(|snapshot| snapshot.error.is_none())
            .and_then(|snapshot| snapshot.value.as_ref())
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|e| e.quota_id.as_ref() == Some(quota_id))
            })
            .filter(|entry| entry.error.is_none());
        if let (Some(provider), Some(entry)) = (provider, entry) {
            let percent = entry.is_percent_window();
            let remaining = entry
                .remaining_fraction()
                .filter(|_| percent)
                .map(|f| f64::from(f * 100.0))
                .or(entry.remaining)
                .or_else(|| {
                    entry
                        .limit
                        .filter(|limit| *limit > 0.0)
                        .zip(entry.used)
                        .map(|(limit, used)| (limit - used).max(0.0))
                });
            if let Some(value) = remaining.or(entry.used) {
                let reading = if percent {
                    format_quota_percent(value)
                } else {
                    let currency = entry.currency.as_deref().filter(|code| {
                        code.len() == 3 && code.bytes().all(|b| b.is_ascii_alphabetic())
                    });
                    format_currency_amount(value, currency)
                };
                let amount = if remaining.is_none() {
                    t!("panel.quota_used", amount = &reading).into_owned()
                } else {
                    reading.clone()
                };
                tooltip = format!(
                    "{tooltip} \u{00b7} {amount} \u{00b7} {} \u{00b7} {}",
                    entry.display_label(),
                    provider.display_name
                );
                #[cfg(target_os = "macos")]
                {
                    title = Some(amount);
                }
                #[cfg(not(target_os = "macos"))]
                {
                    // Keep tiny tray slots to three glyphs. The tooltip carries
                    // the unit and precision. Never put CLI strings into the SVG.
                    let prefix = if remaining.is_none() {
                        "\u{2191}"
                    } else if value < 0.0 {
                        "-"
                    } else {
                        ""
                    };
                    let max = if prefix.is_empty() { 999.0 } else { 99.0 };
                    let magnitude = value.abs();
                    let digits = if magnitude.round() > max {
                        format!("{}+", max as u32 / 10)
                    } else if percent {
                        reading.trim_end_matches('%').to_owned()
                    } else if magnitude > 0.0 && magnitude < 0.1 {
                        if prefix.is_empty() { "<.1" } else { "<1" }.to_owned()
                    } else if magnitude > 0.0 && magnitude < 1.0 {
                        format!("{magnitude:.1}").trim_start_matches('0').to_owned()
                    } else {
                        format!("{magnitude:.0}")
                    };
                    title = Some(format!("{prefix}{digits}"));
                }
            }
        }
        if title.is_none() {
            tooltip = format!("{tooltip} \u{00b7} {}", t!("tray.unavailable"));
        }
    }
    #[cfg(windows)]
    {
        // NOTIFYICONDATAW::szTip includes the UTF-16 terminator.
        let mut units = 0;
        if let Some((end, _)) = tooltip.char_indices().find(|(_, ch)| {
            units += ch.len_utf16();
            units >= 128
        }) {
            tooltip.truncate(end);
        }
    }
    let tray = cx.global::<Tray>();
    let changed = tray.running != Some(running);
    if !changed && tray.title == title && tray.tooltip == tooltip {
        return;
    }
    let tray = cx.global_mut::<Tray>();
    if tray.tooltip != tooltip {
        if let Err(error) = tray.icon.set_tooltip(Some(&tooltip)) {
            eprintln!("cannot update tray tooltip: {error}");
        }
        tray.tooltip = tooltip;
    }
    #[cfg(target_os = "macos")]
    if tray.title != title {
        tray.icon.set_title(title.as_deref());
    }
    #[cfg(target_os = "macos")]
    if changed {
        match render_icon(running, None).and_then(|icon| Ok(tray.icon.set_icon(Some(icon))?)) {
            Ok(()) => tray.running = Some(running),
            Err(error) => eprintln!("cannot update menu bar icon: {error:#}"),
        }
    }
    #[cfg(not(target_os = "macos"))]
    if changed || tray.title != title {
        tray.running = Some(running);
        let requested = title.clone();
        cx.spawn(async move |cx| {
            let badge = requested.clone();
            let icon = smol::unblock(move || render_icon(running, badge.as_deref())).await;
            cx.update(|cx| {
                let tray = cx.global::<Tray>();
                if tray.running == Some(running)
                    && tray.title == requested
                    && let Err(error) = icon.and_then(|icon| Ok(tray.icon.set_icon(Some(icon))?))
                {
                    eprintln!("cannot update tray icon: {error:#}");
                    cx.global_mut::<Tray>().running = None;
                }
            });
        })
        .detach();
    }
    cx.global_mut::<Tray>().title = title;
}

fn render_icon(running: bool, badge: Option<&str>) -> anyhow::Result<Icon> {
    let mut options = resvg::usvg::Options::default();
    let mut numbered_icon = None;
    if let Some(number) = badge {
        // Load fonts once off the UI thread. Text occupies the central 28
        // pixels of the 32px icon, leaving a contrasting rim for either theme.
        static FONTS: std::sync::LazyLock<std::sync::Arc<resvg::usvg::fontdb::Database>> =
            std::sync::LazyLock::new(|| {
                let mut fonts = resvg::usvg::fontdb::Database::new();
                fonts.load_system_fonts();
                std::sync::Arc::new(fonts)
            });
        options.fontdb = FONTS.clone();
        let (bg, fg) = if running {
            ("black", "white")
        } else {
            ("white", "black")
        };
        const TEXT_WIDTH: u32 = 28;
        let width = if number.chars().count() == 1 {
            TEXT_WIDTH / 2
        } else {
            TEXT_WIDTH
        };
        let number = number.replace('<', "&lt;");
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
            <rect x="1" y="2" width="30" height="28" rx="6" fill="{bg}" stroke="{fg}" stroke-width="2"/>
            <text x="16" y="24" text-anchor="middle" font-family="Segoe UI, DejaVu Sans, Liberation Sans, Noto Sans, sans-serif" font-size="22" font-weight="bold" textLength="{width}" lengthAdjust="spacingAndGlyphs" fill="{fg}">{number}</text>
            </svg>"#
        );
        let numbered = resvg::usvg::Tree::from_str(&svg, &options)?;
        if numbered.root().children().iter().any(|node| {
            matches!(node, resvg::usvg::Node::Text(text) if !text.flattened().children().is_empty())
        }) {
            numbered_icon = Some(numbered);
        } else {
            eprintln!("no system font for numeric tray icon");
        }
    }
    let mut pixmap = resvg::tiny_skia::Pixmap::new(ICON_PIXELS, ICON_PIXELS)
        .ok_or_else(|| anyhow::anyhow!("cannot allocate the tray icon"))?;
    if let Some(tree) = &numbered_icon {
        // The numeric badge is drawn directly on the 32px notification canvas.
        resvg::render(
            tree,
            resvg::tiny_skia::Transform::identity(),
            &mut pixmap.as_mut(),
        );
    } else {
        // Composite the console's original color layers in the same order.
        for path in ["app/windmill.svg", "app/windmill-terminal.svg"] {
            let source = crate::assets::product_bytes(path)
                .ok_or_else(|| anyhow::anyhow!("missing tray artwork {path}"))?;
            let tree = resvg::usvg::Tree::from_data(&source, &options)?;
            let scale = ICON_PIXELS as f32 / tree.size().width();
            resvg::render(
                &tree,
                resvg::tiny_skia::Transform::from_scale(scale, scale),
                &mut pixmap.as_mut(),
            );
        }
    }
    // Dim only the stopped mark; the numeric badge already inverts its colors.
    let dim = !running && numbered_icon.is_none();
    let rgba = pixmap
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let color = pixel.demultiply();
            let alpha = if dim {
                color.alpha() / 2
            } else {
                color.alpha()
            };
            [color.red(), color.green(), color.blue(), alpha]
        })
        .collect();
    Ok(Icon::from_rgba(rgba, ICON_PIXELS, ICON_PIXELS)?)
}

/// Where the panel's top-center should sit, in GPUI's logical screen space.
#[cfg(target_os = "macos")]
fn anchor(rect: tray_icon::Rect, _: PhysicalPosition<f64>, _: &App) -> Option<Point<Pixels>> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSScreen;

    let marker = MainThreadMarker::new()?;
    let screens = NSScreen::screens(marker);
    let main_height = screens.firstObject()?.frame().size.height;
    // tray-icon reports physical pixels from a top-left origin; find the
    // screen whose backing scale maps the icon inside its frame.
    screens.iter().find_map(|screen| {
        let scale = screen.backingScaleFactor();
        let frame = screen.frame();
        let x = rect.position.x / scale;
        let width = f64::from(rect.size.width) / scale;
        let bottom = (rect.position.y + f64::from(rect.size.height)) / scale;
        let top_of_screen = main_height - (frame.origin.y + frame.size.height);
        let inside = x >= frame.origin.x && x < frame.origin.x + frame.size.width;
        inside.then(|| {
            point(
                px((x + width / 2.0) as f32),
                px(bottom.max(top_of_screen) as f32),
            )
        })
    })
}

/// Windows keeps the notification area beside the taskbar; the panel opens
/// above it at the work area's corner.
#[cfg(windows)]
fn anchor(_: tray_icon::Rect, _: PhysicalPosition<f64>, cx: &App) -> Option<Point<Pixels>> {
    let display = cx.primary_display()?;
    let bounds = display.visible_bounds();
    Some(point(
        bounds.right() - px(panel::PANEL_WIDTH / 2.0 + 12.0),
        bounds.bottom() - px(panel::PANEL_HEIGHT + 12.0),
    ))
}

/// Linux panels sit on any screen edge and StatusNotifierItem reports only
/// the click point: the panel opens below a click in the top half of the
/// screen and above one in the bottom half, kept inside the work area.
#[cfg(not(any(target_os = "macos", windows)))]
fn anchor(_: tray_icon::Rect, click: PhysicalPosition<f64>, cx: &App) -> Option<Point<Pixels>> {
    let bounds = cx.primary_display()?.visible_bounds();
    let half_width = px(panel::PANEL_WIDTH / 2.0 + 12.0);
    let x = px(click.x as f32)
        .min(bounds.right() - half_width)
        .max(bounds.left() + half_width);
    let y = if px(click.y as f32) < bounds.center().y {
        bounds.top() + px(12.0)
    } else {
        bounds.bottom() - px(panel::PANEL_HEIGHT + 12.0)
    };
    Some(point(x, y))
}
