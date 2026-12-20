use super::*;

pub(super) fn open(state: &Rc<Commander>, path: PathBuf, identity: files::FileIdentity) {
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let query = path.clone();
        let result = gio::spawn_blocking(move || files::read_comment(&query, identity)).await;
        let Some(state) = weak.upgrade() else { return };
        let text = match result {
            Ok(Ok(text)) => text,
            Ok(Err(error)) => {
                state.show_error(crate::tr!("Комментарий"), &error.to_string(), true);
                return;
            }
            Err(_) => {
                state.set_status(crate::tr!("Не удалось прочитать комментарий."));
                return;
            }
        };
        let Some(window) = state.window.upgrade() else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .title(crate::tr!("Комментарий"))
            .transient_for(&window)
            .modal(true)
            .default_width(440)
            .default_height(240)
            .build();
        dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
        let save = dialog.add_button(crate::tr!("Сохранить"), gtk::ResponseType::Accept);
        save.add_css_class("suggested-action");
        let content = dialog.content_area();
        content.set_spacing(8);
        content.set_margin_top(12);
        content.set_margin_start(12);
        content.set_margin_end(12);
        let name = gtk::Label::builder()
            .label(path_label(&path))
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::Middle)
            .build();
        content.append(&name);
        let editor = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::WordChar)
            .build();
        editor.update_property(&[gtk::accessible::Property::Label(crate::tr!(
            "Текст комментария"
        ))]);
        let buffer = editor.buffer();
        buffer.set_text(&text);
        content.append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .child(&editor)
                .build(),
        );
        let hint = gtk::Label::builder()
            .label(crate::tr!("Пустой текст удалит комментарий. До 4096 байт."))
            .xalign(0.0)
            .wrap(true)
            .build();
        hint.add_css_class("dim-label");
        content.append(&hint);
        buffer.connect_changed(move |buffer| {
            let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
            save.set_sensitive(text.len() <= files::COMMENT_LIMIT);
        });
        let weak = Rc::downgrade(&state);
        dialog.connect_response(move |dialog, response| {
            if response == gtk::ResponseType::Accept {
                let text = buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .to_string();
                if text.len() > files::COMMENT_LIMIT {
                    return;
                }
                if let Some(state) = weak.upgrade() {
                    file_menu::execute(
                        &state,
                        crate::tr!("Сохранить комментарий"),
                        vec![(path.clone(), identity)],
                        move |items| {
                            files::write_comment(&items[0].0, items[0].1, &text)?;
                            Ok(crate::tr!("Комментарий сохранён.").into())
                        },
                    );
                }
            }
            dialog.close();
        });
        dialog.present();
    });
}
