use super::*;
use crate::file_commands::{self, RenameRule, Selected};

pub(super) fn open(state: &Rc<Commander>, selected: Vec<Selected>) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("Групповое переименование"))
        .transient_for(&window)
        .default_width(640)
        .default_height(480)
        .modal(true)
        .build();
    dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
    let apply = dialog.add_button(crate::tr!("Переименовать"), gtk::ResponseType::Accept);
    apply.add_css_class("suggested-action");
    apply.set_sensitive(false);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(8);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let mask = gtk::Entry::builder().text("[N][E]").max_length(255).build();
    let find = gtk::Entry::builder().max_length(512).build();
    let replacement = gtk::Entry::builder().max_length(512).build();
    let start = gtk::SpinButton::with_range(0.0, 999999999.0, 1.0);
    start.set_value(1.0);
    let digits = gtk::SpinButton::with_range(1.0, 10.0, 1.0);
    digits.set_value(3.0);
    let regex = gtk::CheckButton::with_label(crate::tr!("Регулярное выражение"));
    let grid = gtk::Grid::builder()
        .row_spacing(6)
        .column_spacing(12)
        .build();
    for (row, (label, widget)) in [
        (crate::tr!("Маска имени"), &mask),
        (crate::tr!("Найти в новом имени"), &find),
        (crate::tr!("Заменить на"), &replacement),
    ]
    .into_iter()
    .enumerate()
    {
        let label = gtk::Label::builder()
            .label(label)
            .xalign(0.0)
            .mnemonic_widget(widget)
            .build();
        widget.set_hexpand(true);
        grid.attach(&label, 0, row as i32, 1, 1);
        grid.attach(widget, 1, row as i32, 1, 1);
    }
    content.append(&grid);
    let counter = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    counter.append(&gtk::Label::new(Some(crate::tr!("Счётчик с"))));
    counter.append(&start);
    counter.append(&gtk::Label::new(Some(crate::tr!("Разрядов"))));
    counter.append(&digits);
    counter.append(&regex);
    content.append(&counter);
    let hint = gtk::Label::builder()
        .label(crate::tr!(
            "[N] — имя, [E] — расширение с точкой, [C] — счётчик. Пример: фото-[C][E]."
        ))
        .xalign(0.0)
        .wrap(true)
        .build();
    hint.add_css_class("dim-label");
    content.append(&hint);
    let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
    content.append(&status);
    let view = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .build();
    content.append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&view)
            .build(),
    );
    let read = Rc::new({
        let (mask, find, replacement, regex, start, digits) = (
            mask.clone(),
            find.clone(),
            replacement.clone(),
            regex.clone(),
            start.clone(),
            digits.clone(),
        );
        move || RenameRule {
            mask: mask.text().to_string(),
            find: find.text().to_string(),
            replacement: replacement.text().to_string(),
            regex: regex.is_active(),
            start: start.value_as_int() as u32,
            digits: digits.value_as_int() as usize,
        }
    });
    // Filesystem checks run off the GTK main thread, and a changed form invalidates the preview.
    let ticket = Rc::new(Cell::new(0_u64));
    let selected = Arc::new(selected);
    let preview = gtk::Button::with_label(crate::tr!("Проверить имена"));
    content.append(&preview);
    let invalidate = {
        let (ticket, apply, status) = (ticket.clone(), apply.clone(), status.clone());
        move || {
            ticket.set(ticket.get().wrapping_add(1));
            apply.set_sensitive(false);
            status.set_text(crate::tr!("Проверьте новые имена перед применением."));
        }
    };
    for entry in [&mask, &find, &replacement] {
        let invalidate = invalidate.clone();
        entry.connect_changed(move |_| invalidate());
    }
    for spin in [&start, &digits] {
        let invalidate = invalidate.clone();
        spin.connect_value_changed(move |_| invalidate());
    }
    regex.connect_toggled(move |_| invalidate());
    preview.connect_clicked({
        let (read, selection) = (read.clone(), selected.clone());
        move |_| {
            let version = ticket.get().wrapping_add(1);
            ticket.set(version);
            let rule = read();
            let (ticket, selection, apply, status, output) = (
                ticket.clone(),
                selection.clone(),
                apply.clone(),
                status.clone(),
                view.buffer(),
            );
            apply.set_sensitive(false);
            status.set_text(crate::tr!("Проверяю имена…"));
            glib::spawn_future_local(async move {
                let items = selection.clone();
                let plan =
                    gio::spawn_blocking(move || file_commands::rename_plan(&items, &rule)).await;
                if ticket.get() != version {
                    return;
                }
                match plan {
                    Ok(Ok(paths)) => {
                        let changed = selection
                            .iter()
                            .zip(&paths)
                            .filter(|((p, _), q)| p != *q)
                            .count();
                        let report = selection
                            .iter()
                            .zip(paths)
                            .take(1000)
                            .map(|((old, _), new)| {
                                format!(
                                    "{}  →  {}",
                                    files::display(old.file_name().unwrap_or_default()),
                                    files::display(new.file_name().unwrap_or_default())
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        output.set_text(&report);
                        let extra = if selection.len() > 1000 {
                            crate::tr!(" Показаны первые 1000 строк.")
                        } else {
                            ""
                        };
                        status.set_text(&crate::trf!(
                            "Имена изменятся: {changed}.{extra}",
                            changed = changed,
                            extra = extra
                        ));
                        apply.set_sensitive(changed > 0);
                    }
                    Ok(Err(e)) => {
                        output.set_text("");
                        status.set_text(&e.to_string());
                    }
                    Err(_) => status.set_text(crate::tr!("Не удалось проверить имена.")),
                }
            });
        }
    });
    let weak = Rc::downgrade(state);
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Accept {
            if !dialog
                .widget_for_response(response)
                .is_some_and(|button| button.is_sensitive())
            {
                return;
            }
            if let Some(state) = weak.upgrade() {
                let rule = read();
                let items = selected.clone();
                rename_undo::perform(
                    &state,
                    crate::tr!("Групповое переименование"),
                    move || file_commands::apply_rename_plan(&items, &rule),
                );
            }
        }
        dialog.close();
    });
    dialog.present();
    preview.emit_clicked();
}
