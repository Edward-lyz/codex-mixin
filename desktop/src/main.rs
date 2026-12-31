//! Codex Mixin desktop shell: a tray (menu bar) app with a status panel and
//! a console window, built on GPUI for macOS, Windows and Linux.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod assets;
mod cli;
mod console;
mod favicon;
mod model;
#[cfg(target_os = "macos")]
mod notification;
mod pages;
mod panel;
mod preferences;
mod provider_order;
mod quota_card;
mod quota_window;
mod sdui;
mod startup;
mod store;
mod theme;
mod tray;
mod updater;
mod widgets;
mod windmill;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use gpui_kit::{ActivationPolicy, QuitMode};

rust_i18n::i18n!("locales", fallback = "en", backend = error_text());

/// Error text shared with the CLI and the web panel.
static ERROR_TEXT: LazyLock<serde_json::Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../shared/locales/errors.json"))
        .expect("invalid bundled error translations")
});

fn error_text() -> rust_i18n::SimpleBackend {
    fn collect(
        prefix: &str,
        value: &serde_json::Value,
        locales: &mut HashMap<String, HashMap<Cow<'static, str>, Cow<'static, str>>>,
    ) {
        for (name, value) in value.as_object().into_iter().flatten() {
            if let Some(text) = value.as_str() {
                locales
                    .entry(name.clone())
                    .or_default()
                    .insert(prefix.to_owned().into(), text.to_owned().into());
            } else if prefix.is_empty() {
                collect(name, value, locales);
            } else {
                collect(&format!("{prefix}.{name}"), value, locales);
            }
        }
    }

    let mut locales = HashMap::new();
    collect("", &ERROR_TEXT, &mut locales);
    let mut backend = rust_i18n::SimpleBackend::new();
    for (locale, messages) in locales {
        backend.add_translations(locale.into(), messages);
    }
    backend
}

/// Translates a key into a `SharedString` for GPUI builders.
macro_rules! tr {
    ($($arg:tt)*) => {
        gpui_kit::SharedString::from(rust_i18n::t!($($arg)*))
    };
}
pub(crate) use tr;

fn main() {
    #[cfg(target_os = "macos")]
    if let Some(result) = notification::run_if_requested() {
        if let Err(error) = result {
            eprintln!("cannot deliver desktop notification: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    if updater::run_helper_if_requested() {
        return;
    }
    let preview = std::env::args_os().any(|arg| arg == "--usage-preview");
    if !preview {
        updater::clean_up_after_update();
    }
    let background_update = std::env::args_os().any(|arg| arg == updater::BACKGROUND_RELAUNCH_ARG);
    let update_relaunch =
        background_update || std::env::args_os().any(|arg| arg == updater::FOREGROUND_RELAUNCH_ARG);
    let background = background_update || std::env::args_os().any(|arg| arg == "--background");
    if !preview && startup::skip_launch(background) {
        return;
    }
    #[cfg(target_os = "macos")]
    if !preview && !background {
        startup::handoff_desktop_login();
    }
    #[cfg(target_os = "macos")]
    disable_touch_bar();
    let locale = sys_locale::get_locale().unwrap_or_default();
    rust_i18n::set_locale(if locale.starts_with("zh") {
        "zh-CN"
    } else {
        "en"
    });

    let application = gpui_kit::application().with_assets(assets::Assets);
    // Launching the app again from Finder or the Dock shows the console.
    application.on_reopen(|cx| {
        store::Store::reopen(cx);
        console::Console::open(None, cx);
    });
    application.run(move |cx| {
        gpui_kit::init(cx);
        if let Err(error) = theme::init(cx) {
            eprintln!("cannot load the product theme: {error:#}");
        }
        // A tray app stays alive with every window closed and stays out
        // of the Dock until the console opens.
        cx.set_quit_mode(if preview {
            QuitMode::LastWindowClosed
        } else {
            QuitMode::Explicit
        });
        cx.set_activation_policy(ActivationPolicy::Accessory);
        console::init(cx);
        let cli = match cli::Cli::locate() {
            Ok(cli) => cli,
            Err(error) => {
                eprintln!("{error:#}");
                cx.quit();
                return;
            }
        };
        let panel = cli.clone();
        cx.on_app_quit(move |_| {
            panel.close_browser_panel();
            async {}
        })
        .detach();
        store::Store::init(cli, background && !preview, update_relaunch, preview, cx);
        if preview {
            console::Console::open(Some(console::Page::Usage), cx);
            return;
        }
        updater::Updater::init(cx);
        tray::install(cx);
        if !background {
            console::Console::open(None, cx);
        }
    });
}

/// The app has no Touch Bar items; turning the legacy Touch Bar API off avoids
/// unnecessary AppKit Touch Bar finder work as defense in depth alongside the
/// `accesskit_macos` >= 0.27.2 KVO teardown fix in GPUI.
#[cfg(target_os = "macos")]
fn disable_touch_bar() {
    objc2_foundation::NSUserDefaults::standardUserDefaults().setBool_forKey(
        false,
        objc2_foundation::ns_string!("NSFunctionBarAPIEnabled"),
    );
}
