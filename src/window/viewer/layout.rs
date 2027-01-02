use super::*;

fn button(icon: &str, hint: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_tooltip_text(Some(hint));
    button.update_property(&[gtk::accessible::Property::Label(hint)]);
    button
}

fn group(widgets: &[&gtk::Button]) -> gtk::Box {
    let group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    group.add_css_class("linked");
    for widget in widgets {
        group.append(*widget);
    }
    group
}

fn pages(browser: &impl IsA<gtk::Widget>, viewer: &impl IsA<gtk::Widget>) -> gtk::Stack {
    let stack = gtk::Stack::builder()
        .hhomogeneous(false)
        .vhomogeneous(false)
        .build();
    stack.add_named(browser, Some("files"));
    stack.add_named(viewer, Some("viewer"));
    stack
}

impl Panel {
    pub(in crate::window) fn new(
        window: &gtk::ApplicationWindow,
        header: &gtk::HeaderBar,
        files: &gtk::Box,
    ) -> Self {
        let bar = gtk::HeaderBar::new();
        let back = button("go-previous-symbolic", crate::tr!("Назад (Alt+←)"));
        let forward = button("go-next-symbolic", crate::tr!("Вперёд (Alt+→)"));
        let close = button(
            "go-previous-symbolic",
            crate::tr!("Вернуться к панелям (Esc)"),
        );
        close.set_child(Some(&gtk::Label::new(Some(crate::tr!("К панелям")))));
        let title = gtk::Label::builder()
            .ellipsize(pango::EllipsizeMode::Middle)
            .max_width_chars(72)
            .build();
        title.add_css_class("title");
        bar.pack_start(&close);
        bar.pack_start(&group(&[&back, &forward]));
        bar.set_title_widget(Some(&title));
        let find = button("edit-find-symbolic", crate::tr!("Найти в тексте (Ctrl+F)"));
        bar.pack_end(&find);
        let headers = pages(header, &bar);
        window.set_titlebar(Some(&headers));

        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        toolbar.add_css_class("pane-bar");
        let mode = gtk::ComboBoxText::new();
        mode.set_tooltip_text(Some(crate::tr!("Способ просмотра")));
        mode.update_property(&[gtk::accessible::Property::Label(crate::tr!(
            "Способ просмотра"
        ))]);
        toolbar.append(&mode);
        let external = button(
            "window-new-symbolic",
            crate::tr!("Открыть интерактивное окно WLX"),
        );
        toolbar.append(&external);
        let spinner = gtk::Spinner::new();
        toolbar.append(&spinner);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        toolbar.append(&spacer);
        let wrap = gtk::ToggleButton::builder()
            .icon_name("format-justify-fill-symbolic")
            .active(true)
            .tooltip_text(crate::tr!("Переносить длинные строки"))
            .build();
        toolbar.append(&wrap);
        let smaller = button("zoom-out-symbolic", crate::tr!("Уменьшить (Ctrl+−)"));
        let larger = button("zoom-in-symbolic", crate::tr!("Увеличить (Ctrl++)"));
        let reset = gtk::Button::with_label("100%");
        reset.set_tooltip_text(Some(crate::tr!("Исходный масштаб (Ctrl+0)")));
        reset.add_css_class("viewer-scale");
        toolbar.append(&group(&[&smaller, &reset, &larger]));
        body.append(&toolbar);

        let search = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        search.add_css_class("pane-bar");
        search.set_visible(false);
        let query = gtk::SearchEntry::builder()
            .hexpand(true)
            .placeholder_text(crate::tr!("Найти в тексте"))
            .build();
        let previous = button(
            "go-up-symbolic",
            crate::tr!("Предыдущее совпадение (Shift+Enter)"),
        );
        let next = button(
            "go-down-symbolic",
            crate::tr!("Следующее совпадение (Enter)"),
        );
        let dismiss = button("window-close-symbolic", crate::tr!("Закрыть поиск (Esc)"));
        search.append(&query);
        search.append(&group(&[&previous, &next]));
        search.append(&dismiss);
        body.append(&search);

        let surface = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        let text = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(24)
            .right_margin(24)
            .top_margin(18)
            .bottom_margin(18)
            .pixels_below_lines(2)
            .build();
        let text_area = gtk::ScrolledWindow::builder().child(&text).build();
        surface.add_named(&text_area, Some("text"));
        let picture = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Contain)
            .can_shrink(true)
            .hexpand(true)
            .vexpand(true)
            .build();
        let image_area = gtk::ScrolledWindow::builder()
            .child(&picture)
            .focusable(true)
            .build();
        image_area.add_css_class("viewer-image");
        surface.add_named(&image_area, Some("picture"));
        let empty = gtk::Box::new(gtk::Orientation::Vertical, 14);
        empty.set_valign(gtk::Align::Center);
        empty.set_halign(gtk::Align::Center);
        empty.set_margin_start(24);
        empty.set_margin_end(24);
        let icon = gtk::Image::from_icon_name("document-preview-symbolic");
        icon.set_pixel_size(48);
        icon.add_css_class("dim-label");
        empty.append(&icon);
        let message = gtk::Label::builder()
            .justify(gtk::Justification::Center)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .max_width_chars(56)
            .selectable(true)
            .build();
        empty.append(&message);
        surface.add_named(&empty, Some("message"));
        body.append(&surface);

        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        footer.add_css_class("pane-info");
        let status = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        footer.append(&status);
        let hint = gtk::Label::new(Some(crate::tr!("Esc — к файлам")));
        hint.add_css_class("dim-label");
        footer.append(&hint);
        body.append(&footer);
        let pages = pages(files, &body);
        window.set_child(Some(&pages));

        Self {
            pages,
            headers,
            title,
            back,
            forward,
            close,
            find,
            mode,
            external,
            spinner,
            wrap,
            smaller,
            larger,
            reset,
            search,
            query,
            previous,
            next,
            dismiss,
            surface,
            text,
            text_area,
            picture,
            image_area,
            message,
            status,
            history: Default::default(),
            index: Cell::new(0),
            ticket: Cell::new(0),
            cancel: Default::default(),
            native: Default::default(),
            scale: Default::default(),
            display: Default::default(),
            plugin: Default::default(),
            timer: Default::default(),
            updating: Cell::new(false),
            zoom: Cell::new(0),
        }
    }
}
