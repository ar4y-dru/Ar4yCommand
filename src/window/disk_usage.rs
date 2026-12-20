use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use gtk::{gio, glib, pango, prelude::*};

use super::{Commander, path_label};
use crate::{
    disk_usage::{self, Item, Report, Space},
    locations::Location,
    panel::size_text,
};

#[derive(Clone)]
struct Row {
    item: Item,
    total: u64,
}

pub(super) fn open(state: &Rc<Commander>) {
    if state.panes.iter().any(|pane| pane.loading.get()) {
        state.set_status(crate::tr!("Дождитесь загрузки обеих папок."));
        return;
    }
    let pane_index = state.active.get();
    let pane = &state.panes[pane_index];
    let Some(folder) = pane.local_dir() else {
        state.set_status(crate::tr!(
            "Откройте локальную папку для анализа дискового пространства."
        ));
        return;
    };
    let Some(parent) = state.window.upgrade() else {
        return;
    };

    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("Анализ дискового пространства"))
        .transient_for(&parent)
        .modal(true)
        .default_width(820)
        .default_height(620)
        .build();
    let start = dialog.add_button(crate::tr!("Сканировать"), gtk::ResponseType::Accept);
    start.add_css_class("suggested-action");
    let stop = dialog.add_button(crate::tr!("Остановить"), gtk::ResponseType::Other(1));
    stop.set_sensitive(false);
    dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
    dialog.set_default_response(gtk::ResponseType::Accept);

    let content = dialog.content_area();
    content.set_spacing(10);
    content.set_margin_top(14);
    content.set_margin_bottom(14);
    content.set_margin_start(16);
    content.set_margin_end(16);

    let chooser_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let folder_caption = gtk::Label::new(Some(crate::tr!("Папка")));
    let entry = gtk::Entry::builder()
        .text(path_label(&folder))
        .hexpand(true)
        .activates_default(true)
        .build();
    entry.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Папка для анализа"
    ))]);
    let choose = gtk::Button::with_label(crate::tr!("Выбрать…"));
    chooser_row.append(&folder_caption);
    chooser_row.append(&entry);
    chooser_row.append(&choose);
    content.append(&chooser_row);

    let hint = gtk::Label::builder()
        .label(crate::tr!(
            "Показаны непосредственные объекты выбранной папки. Размеры считаются по файлам, \
             без перехода по символическим ссылкам; файлы на диске не изменяются."
        ))
        .xalign(0.0)
        .wrap(true)
        .build();
    hint.add_css_class("dim-label");
    content.append(&hint);

    let status = gtk::Label::builder()
        .label(crate::tr!("Выберите папку и начните сканирование."))
        .xalign(0.0)
        .wrap(true)
        .build();
    let progress = gtk::ProgressBar::new();
    progress.set_hexpand(true);
    progress.set_visible(false);
    content.append(&status);
    content.append(&progress);

    let summary = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .build();
    content.append(&summary);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    header.set_margin_start(10);
    header.set_margin_end(10);
    header.set_margin_top(2);
    header.set_margin_bottom(2);
    let size_head = gtk::Label::builder()
        .label(crate::tr!("Размер"))
        .xalign(1.0)
        .width_chars(13)
        .build();
    let share_head = gtk::Label::builder()
        .label(crate::tr!("Доля"))
        .xalign(1.0)
        .width_chars(7)
        .build();
    let name_head = gtk::Label::builder()
        .label(crate::tr!("Объект"))
        .xalign(0.0)
        .hexpand(true)
        .build();
    let detail_head = gtk::Label::builder()
        .label(crate::tr!("Состав"))
        .xalign(0.0)
        .width_chars(25)
        .build();
    for label in [&size_head, &share_head, &name_head, &detail_head] {
        label.add_css_class("dim-label");
    }
    header.append(&size_head);
    header.append(&share_head);
    header.append(&name_head);
    header.append(&detail_head);
    content.append(&header);

    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let selection = gtk::SingleSelection::new(Some(store.clone()));
    selection.set_autoselect(false);
    selection.set_can_unselect(true);
    let list = gtk::ListView::new(Some(selection.clone()), Some(row_factory()));
    list.set_single_click_activate(false);
    list.set_show_separators(true);
    list.add_css_class("boxed-list");
    list.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Крупнейшие объекты"
    ))]);
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .has_frame(true)
        .child(&list)
        .build();
    let empty = gtk::Label::builder()
        .label(crate::tr!("Результатов пока нет."))
        .wrap(true)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    empty.add_css_class("dim-label");
    let stack = gtk::Stack::new();
    stack.add_named(&scroll, Some("list"));
    stack.add_named(&empty, Some("empty"));
    stack.set_visible_child_name("empty");
    stack.set_vexpand(true);
    content.append(&stack);

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let footer_hint = gtk::Label::builder()
        .label(crate::tr!(
            "Двойной щелчок покажет объект в активной панели."
        ))
        .xalign(0.0)
        .hexpand(true)
        .wrap(true)
        .build();
    footer_hint.add_css_class("dim-label");
    let reveal = gtk::Button::with_label(crate::tr!("Показать в панели"));
    reveal.set_sensitive(false);
    footer.append(&footer_hint);
    footer.append(&reveal);
    content.append(&footer);

    let shown: Rc<RefCell<Vec<Item>>> = Default::default();
    let report_root: Rc<RefCell<Option<PathBuf>>> = Default::default();
    let running: Rc<RefCell<Option<Arc<AtomicBool>>>> = Default::default();
    let latest_progress: Arc<Mutex<Option<(PathBuf, u64)>>> = Default::default();

    let pick_folder = {
        let entry = entry.downgrade();
        let parent = parent.clone();
        move |_: &gtk::Button| {
            let Some(entry) = entry.upgrade() else {
                return;
            };
            let current = entered_path(&entry.text());
            let parent = parent.clone();
            glib::spawn_future_local(async move {
                if let Some(path) = choose_folder(&parent, &current).await {
                    entry.set_text(&path_label(&path));
                }
            });
        }
    };
    choose.connect_clicked(pick_folder);

    let reveal_selected = {
        let weak = Rc::downgrade(state);
        let weak_dialog = dialog.downgrade();
        let selection = selection.clone();
        let shown = shown.clone();
        let report_root = report_root.clone();
        let status = status.clone();
        Rc::new(move || {
            let selected = selection.selected();
            let Some(item) = shown.borrow().get(selected as usize).cloned() else {
                return;
            };
            let Some(root) = report_root.borrow().clone() else {
                return;
            };
            let (Some(state), Some(dialog)) = (weak.upgrade(), weak_dialog.upgrade()) else {
                return;
            };
            if !state.can_navigate() {
                status.set_text(crate::tr!("Дождитесь завершения файловой операции."));
                return;
            }
            state.reveal[pane_index].replace(Some(item.path));
            state.navigate(pane_index, Location::Local(root));
            dialog.close();
            state.focus_pane(pane_index);
        })
    };
    let activate_reveal = reveal_selected.clone();
    list.connect_activate(move |_, _| activate_reveal());
    let click_reveal = reveal_selected.clone();
    reveal.connect_clicked(move |_| click_reveal());

    let selection_reveal = reveal.downgrade();
    selection.connect_selection_changed(move |selection, _, _| {
        if let Some(button) = selection_reveal.upgrade() {
            button.set_sensitive(selection.selected() != gtk::INVALID_LIST_POSITION);
        }
    });

    let start_scan = Rc::new({
        let weak_dialog = dialog.downgrade();
        let entry = entry.clone();
        let choose = choose.clone();
        let start = start.clone();
        let stop = stop.clone();
        let status = status.clone();
        let progress = progress.clone();
        let summary = summary.clone();
        let empty = empty.clone();
        let stack = stack.clone();
        let store = store.clone();
        let selection = selection.clone();
        let reveal = reveal.clone();
        let shown = shown.clone();
        let report_root = report_root.clone();
        let running = running.clone();
        let latest_progress = latest_progress.clone();
        move || {
            if running.borrow().is_some() {
                return;
            }
            let root = entered_path(&entry.text());
            if !root.is_absolute() {
                status.set_text(crate::tr!("Укажите абсолютный путь к локальной папке."));
                return;
            }
            let Some(dialog) = weak_dialog.upgrade() else {
                return;
            };

            entry.set_sensitive(false);
            choose.set_sensitive(false);
            start.set_sensitive(false);
            stop.set_sensitive(true);
            progress.set_visible(true);
            progress.pulse();
            status.set_text(crate::tr!("Сканирую папку…"));
            summary.set_text(crate::tr!("Идёт подсчёт размеров…"));
            empty.set_text(crate::tr!("Сканирование ещё не завершено."));
            stack.set_visible_child_name("empty");
            shown.borrow_mut().clear();
            report_root.take();
            reveal.set_sensitive(false);
            store.splice(0, store.n_items(), &[] as &[glib::BoxedAnyObject]);
            selection.set_selected(gtk::INVALID_LIST_POSITION);

            let cancel = Arc::new(AtomicBool::new(false));
            running.replace(Some(cancel.clone()));
            if let Ok(mut latest) = latest_progress.lock() {
                *latest = None;
            }

            let updates = latest_progress.clone();
            let weak_dialog_timer = dialog.downgrade();
            let weak_status = status.downgrade();
            let weak_progress = progress.downgrade();
            let running_timer = running.clone();
            let timer = glib::timeout_add_local(Duration::from_millis(120), move || {
                if weak_dialog_timer
                    .upgrade()
                    .is_none_or(|dialog| !dialog.is_visible())
                    || running_timer.borrow().is_none()
                {
                    return glib::ControlFlow::Break;
                }
                if let Some((path, bytes)) = updates.lock().ok().and_then(|latest| latest.clone()) {
                    if let Some(status) = weak_status.upgrade() {
                        status.set_text(&crate::trf!(
                            "Сканирую: {} · уже просмотрено {}",
                            path_label(&path),
                            size_text(bytes)
                        ));
                    }
                }
                if let Some(progress) = weak_progress.upgrade() {
                    progress.pulse();
                }
                glib::ControlFlow::Continue
            });

            let (worker_root, worker_cancel, worker_progress) =
                (root.clone(), cancel.clone(), latest_progress.clone());
            let weak_dialog_done = dialog.downgrade();
            let entry = entry.clone();
            let choose = choose.clone();
            let start = start.clone();
            let stop = stop.clone();
            let progress = progress.clone();
            let status = status.clone();
            let summary = summary.clone();
            let empty = empty.clone();
            let stack = stack.clone();
            let store = store.clone();
            let selection = selection.clone();
            let shown = shown.clone();
            let report_root = report_root.clone();
            let running = running.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    let space = disk_usage::space(&worker_root);
                    let report =
                        disk_usage::scan(&worker_root, &worker_cancel, &mut |path, bytes| {
                            if let Ok(mut latest) = worker_progress.lock() {
                                *latest = Some((path.to_path_buf(), bytes));
                            }
                        })?;
                    Ok::<_, String>((report, space))
                })
                .await;
                running.replace(None);
                timer.remove();
                let Some(dialog) = weak_dialog_done.upgrade() else {
                    return;
                };
                if !dialog.is_visible() {
                    return;
                }

                entry.set_sensitive(true);
                choose.set_sensitive(true);
                start.set_sensitive(true);
                stop.set_sensitive(false);
                progress.set_visible(false);
                match result {
                    Ok(Ok((report, space))) => {
                        summary.set_text(&summary_text(&report, space));
                        status.set_text(&result_status(&report));
                        shown.replace(report.items.clone());
                        report_root.replace(Some(report.root.clone()));
                        let rows: Vec<_> = report
                            .items
                            .iter()
                            .cloned()
                            .map(|item| {
                                glib::BoxedAnyObject::new(Row {
                                    item,
                                    total: report.total,
                                })
                            })
                            .collect();
                        store.splice(0, store.n_items(), &rows);
                        selection.set_selected(gtk::INVALID_LIST_POSITION);
                        if report.items.is_empty() {
                            empty.set_text(if report.cancelled {
                                crate::tr!("Сканирование остановлено до получения результатов.")
                            } else {
                                crate::tr!("В выбранной папке нет дочерних объектов.")
                            });
                            stack.set_visible_child_name("empty");
                        } else {
                            stack.set_visible_child_name("list");
                        }
                    }
                    Ok(Err(error)) => {
                        summary.set_text(crate::tr!(
                            "Папка не проанализирована. Файлы на диске не изменены."
                        ));
                        status.set_text(&error);
                        empty.set_text(&error);
                        stack.set_visible_child_name("empty");
                    }
                    Err(_) => {
                        summary.set_text(crate::tr!(
                            "Папка не проанализирована. Файлы на диске не изменены."
                        ));
                        status.set_text(crate::tr!("Фоновая задача сканирования прервалась."));
                        empty.set_text(crate::tr!("Сканирование прервалось."));
                        stack.set_visible_child_name("empty");
                    }
                }
            });
        }
    });

    let on_response = start_scan.clone();
    let running_on_response = running.clone();
    let stop_on_response = stop.clone();
    let status_on_response = status.clone();
    dialog.connect_response(move |dialog, response| match response {
        gtk::ResponseType::Accept => on_response(),
        gtk::ResponseType::Other(1) => {
            if let Some(cancel) = running_on_response.borrow().as_ref() {
                cancel.store(true, Ordering::Relaxed);
                stop_on_response.set_sensitive(false);
                status_on_response.set_text(crate::tr!("Останавливаю сканирование…"));
            }
        }
        _ => {
            if let Some(cancel) = running_on_response.borrow().as_ref() {
                cancel.store(true, Ordering::Relaxed);
            }
            dialog.close();
        }
    });
    let running_on_close = running.clone();
    dialog.connect_close_request(move |_| {
        if let Some(cancel) = running_on_close.borrow().as_ref() {
            cancel.store(true, Ordering::Relaxed);
        }
        glib::Propagation::Proceed
    });

    dialog.present();
    let initial = start_scan;
    glib::idle_add_local_once(move || initial());
}

fn entered_path(text: &str) -> PathBuf {
    let text = text.trim();
    if text == "~" {
        return glib::home_dir();
    }
    if let Some(rest) = text.strip_prefix("~/") {
        return glib::home_dir().join(rest);
    }
    PathBuf::from(text)
}

async fn choose_folder(parent: &gtk::ApplicationWindow, current: &Path) -> Option<PathBuf> {
    let dialog = gtk::FileChooserDialog::new(
        Some(crate::tr!("Выберите папку для анализа")),
        Some(parent),
        gtk::FileChooserAction::SelectFolder,
        &[
            (crate::tr!("Отмена"), gtk::ResponseType::Cancel),
            (crate::tr!("Выбрать"), gtk::ResponseType::Accept),
        ],
    );
    dialog.set_modal(true);
    dialog.set_destroy_with_parent(true);
    dialog.set_default_response(gtk::ResponseType::Accept);
    let current = gio::File::for_path(current);
    let _ = dialog.set_current_folder(Some(&current));
    let response = dialog.run_future().await;
    let path = (response == gtk::ResponseType::Accept)
        .then(|| dialog.file())
        .flatten()
        .and_then(|file| file.path());
    dialog.close();
    path
}

fn row_factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.set_margin_start(10);
        row.set_margin_end(10);
        row.set_margin_top(5);
        row.set_margin_bottom(5);
        let size = gtk::Label::builder().xalign(1.0).width_chars(13).build();
        let share = gtk::Label::builder().xalign(1.0).width_chars(7).build();
        let name = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::Middle)
            .build();
        let detail = gtk::Label::builder()
            .xalign(0.0)
            .width_chars(25)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        detail.add_css_class("dim-label");
        row.append(&size);
        row.append(&share);
        row.append(&name);
        row.append(&detail);
        item.set_child(Some(&row));
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let object = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
        let bound = object.borrow::<Row>();
        let source = &bound.item;
        let row = item.child().and_downcast::<gtk::Box>().unwrap();
        let size = row.first_child().and_downcast::<gtk::Label>().unwrap();
        let share = size.next_sibling().and_downcast::<gtk::Label>().unwrap();
        let name = share.next_sibling().and_downcast::<gtk::Label>().unwrap();
        let detail = name.next_sibling().and_downcast::<gtk::Label>().unwrap();
        size.set_text(&size_text(source.size));
        share.set_text(&share_text(source.size, bound.total));
        name.set_text(&source.name);
        detail.set_text(&detail_text(source));
        row.set_tooltip_text(Some(&path_label(&source.path)));
    });
    factory
}

fn detail_text(item: &Item) -> String {
    if item.is_dir {
        crate::trf!("файлов: {} · папок: {}", item.files, item.dirs)
    } else {
        crate::tr!("файл").to_owned()
    }
}

fn share_text(size: u64, total: u64) -> String {
    if total == 0 {
        return "0 %".to_owned();
    }
    format!("{:.1} %", size as f64 * 100.0 / total as f64)
}

fn summary_text(report: &Report, space: Option<Space>) -> String {
    let filesystem = space.map_or_else(
        || crate::tr!("Сведения о файловой системе недоступны.").to_owned(),
        |space| {
            crate::trf!(
                "Файловая система: всего {}, свободно {}, занято {}.",
                size_text(space.total),
                size_text(space.available),
                size_text(space.total.saturating_sub(space.available)),
            )
        },
    );
    crate::trf!(
        "{filesystem}\nВ папке: {} · файлов и ссылок: {} · папок: {}.",
        size_text(report.total),
        report.files,
        report.dirs,
        filesystem = filesystem
    )
}

fn result_status(report: &Report) -> String {
    let mut text = if report.cancelled {
        crate::trf!(
            "Сканирование остановлено. Получены данные о {} объектах.",
            report.items.len()
        )
    } else {
        crate::trf!("Показаны крупнейшие объекты: {}.", report.items.len())
    };
    if report.hidden != 0 {
        text.push_str(&crate::trf!(
            " Не показано из-за ограничения списка: {}.",
            report.hidden
        ));
    }
    if report.errors != 0 {
        text.push_str(&crate::trf!(
            " Не удалось прочитать или проверить объектов: {}.",
            report.errors
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_is_formatted_as_a_percentage() {
        assert_eq!(share_text(25, 100), "25.0 %");
        assert_eq!(share_text(1, 0), "0 %");
        assert_eq!(share_text(100, 100), "100.0 %");
    }

    #[test]
    fn entered_paths_accept_a_tilde() {
        assert_eq!(entered_path("  ~/Music  "), glib::home_dir().join("Music"));
        assert_eq!(entered_path("~"), glib::home_dir());
        assert_eq!(entered_path("/tmp"), PathBuf::from("/tmp"));
    }
}
