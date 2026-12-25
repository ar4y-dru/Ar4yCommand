mod archive;
mod disk_usage;
mod file_commands;
mod files;
mod i18n;
mod locations;
mod panel;
mod plugins;
mod preview;
mod search;
mod settings;
mod theme;
mod wdx;
mod window;
mod workspace;

use gtk::{gdk, gio, glib, prelude::*};

const APP_ID: &str = "com.ar4y.Ar4yCommander";

fn main() -> glib::ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--version")) {
        println!("ar4yCommander {}", env!("CARGO_PKG_VERSION"));
        return glib::ExitCode::SUCCESS;
    }
    if wdx::maybe_run_worker() {
        return glib::ExitCode::SUCCESS;
    }
    let settings = settings::Settings::load();
    let language = settings
        .explicit_language()
        .as_deref()
        .and_then(i18n::Language::from_code)
        .unwrap_or_else(i18n::system_language);
    i18n::set_language(language);
    let flags = if settings.get(settings::OptionId::Unique) {
        gio::ApplicationFlags::empty()
    } else {
        gio::ApplicationFlags::NON_UNIQUE
    };
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(flags)
        .build();
    app.connect_startup(|app| {
        theme::follow_system(app);
        gtk::Window::set_default_icon_name(APP_ID);

        let css = gtk::CssProvider::new();
        css.load_from_data(include_str!("style.css"));
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });
    let building = std::rc::Rc::new(std::cell::Cell::new(false));
    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
        } else if !building.replace(true) {
            let app = app.clone();
            let hold = app.hold();
            let building = building.clone();
            glib::spawn_future_local(async move {
                window::build(&app).await;
                building.set(false);
                drop(hold);
            });
        }
    });
    app.run()
}
