//! `capsule-desktop [FOLDER]...`: the Linux app. Each folder is a library, and gets a window.

use std::io::Write as _;

use capsule_app::logging::{self, Client, Options, Shown};
use capsule_desktop::library::Intent;
use capsule_desktop::remember::Keys;
use capsule_desktop::strings::Strings;
use capsule_desktop::window::Window;
use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;

/// The name the desktop knows the app by, which its `.desktop` file and its icon carry too.
const APP_ID: &str = "com.justin13888.capsule";

fn main() -> glib::ExitCode {
    // First, because this may be the process that reads one photo and nothing else.
    capsule_library::decoder::start();
    let options = Options {
        client: Client::Desktop,
        version: env!("CARGO_PKG_VERSION"),
        command: "",
        shown: Shown::WhenAsked,
    };
    // For who started it in a terminal; the app itself works without a log.
    let log = logging::start(
        options,
        Box::new(|trouble| {
            // No `eprintln!`, which panics when nobody reads stderr.
            let _ = writeln!(std::io::stderr(), "capsule-desktop: the log: {trouble}");
        }),
    );

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    // GTK is there from startup on, and a call to it before that ends the app.
    app.connect_startup(|_| gtk4::Window::set_default_icon_name(APP_ID));
    app.connect_activate(|app| match app.active_window() {
        Some(window) => window.present(),
        None => {
            show_window(app);
        }
    });
    app.connect_open(|app, folders, _| {
        for folder in folders {
            let window = show_window(app);
            if let Some(path) = folder.path() {
                window.choose(path, Intent::Open);
            } else {
                tracing::warn!(uri = %folder.uri(), "not a local folder");
            }
        }
    });
    let ended = app.run();
    log.end(ended.get());
    ended
}

fn show_window(app: &adw::Application) -> Window {
    let strings = Strings::for_languages(glib::language_names());
    gtk4::Widget::set_default_direction(if strings.is_right_to_left() {
        gtk4::TextDirection::Rtl
    } else {
        gtk4::TextDirection::Ltr
    });
    let window = Window::new(strings);
    window.remember_with(Keys::of_this_user());
    window.set_application(Some(app));
    window.present();
    tracing::debug!("window shown");
    window
}
