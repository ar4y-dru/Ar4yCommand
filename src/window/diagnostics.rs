use super::*;

pub(super) fn open(state: &Rc<Commander>) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("О программе"))
        .transient_for(&window)
        .default_width(550)
        .modal(true)
        .build();
    dialog.add_button(crate::tr!("Скопировать сведения"), gtk::ResponseType::Apply);
    dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
    let os = glib::os_info("PRETTY_NAME").map_or_else(|| "Linux".into(), |name| name.to_string());
    let gdk = gdk::Display::default()
        .map_or_else(|| "—".into(), |display| display.type_().name().to_string());
    let flatpak = if Path::new("/.flatpak-info").is_file() {
        "Flatpak"
    } else {
        crate::tr!("Нативный запуск")
    };
    let diagnostics = super::system_actions::installation_diagnostics();
    let conflict = diagnostics.conflict.map_or_else(
        || crate::tr!("Других копий ar4ycommander не найдено.").to_owned(),
        |path| crate::trf!("Найдена другая копия: {}", path = path),
    );
    let text = crate::trf!(
        "ar4yCommander {}\n{os} · {}\n{flatpak}\nИсточник: {source}\nБинарник: {executable}\n{path_note}\n{conflict}\nОбновление: {update_guidance}\n\nGTK {}.{}.{} · {gdk}\nМасштаб GTK: {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        gtk::major_version(),
        gtk::minor_version(),
        gtk::micro_version(),
        window.scale_factor(),
        os = os,
        flatpak = flatpak,
        source = diagnostics.source,
        executable = diagnostics.executable,
        path_note = diagnostics.path_note,
        conflict = conflict,
        update_guidance = diagnostics.update_guidance,
        gdk = gdk
    );
    let label = gtk::Label::builder()
        .label(&text)
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    dialog.content_area().append(&label);
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Apply {
            dialog.clipboard().set_text(&text);
        } else {
            dialog.close();
        }
    });
    dialog.present();
}
