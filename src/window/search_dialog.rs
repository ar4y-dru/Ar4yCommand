use std::{
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use super::{Commander, path_label};
use crate::{
    locations::Location,
    search::{self, Query},
};
use gtk::{gio, glib, pango, prelude::*};

const FIELD_LABELS: [&str; 10] = [
    "Имя файла или маска",
    "Папка поиска",
    "Глубина (пусто — без ограничения)",
    "Текст или HEX",
    "Размер от, КиБ",
    "Размер до, КиБ",
    "Изменён с (ГГГГ-ММ-ДД)",
    "Изменён по (ГГГГ-ММ-ДД)",
    "Не старше, дней",
    "Старше, дней",
];
const FLAGS: [&str; 11] = [
    "Регулярное выражение для имени",
    "Только выделенные файлы и папки",
    "Учитывать регистр",
    "Только целые слова",
    "Регулярное выражение для текста",
    "HEX-байты",
    "Без указанного текста",
    "Читать содержимое архивов и офисных контейнеров",
    "Включать скрытые",
    "Только для чтения",
    "Поиск дубликатов",
];

struct Form {
    fields: [gtk::Entry; 10],
    flags: [gtk::CheckButton; 11],
    encoding: gtk::DropDown,
    kind: gtk::DropDown,
    duplicates: gtk::DropDown,
    plugin: [gtk::Entry; 3],
}

fn row(label: &str, widget: &impl IsA<gtk::Widget>) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let caption = gtk::Label::builder()
        .label(label)
        .xalign(0.0)
        .width_chars(32)
        .build();
    widget.set_hexpand(true);
    row.append(&caption);
    row.append(widget);
    row
}

fn page(content: &gtk::Box) -> gtk::ScrolledWindow {
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(16);
    content.set_margin_end(16);
    gtk::ScrolledWindow::builder()
        .child(content)
        .min_content_height(265)
        .max_content_height(330)
        .propagate_natural_height(true)
        .build()
}

impl Form {
    fn new(folder: &str, selected: bool, hidden: bool) -> Self {
        let fields: [gtk::Entry; 10] = std::array::from_fn(|_| gtk::Entry::new());
        fields[0].set_placeholder_text(Some("Например *.rs"));
        fields[1].set_text(folder);
        let flags = FLAGS.map(gtk::CheckButton::with_label);
        flags[1].set_sensitive(selected);
        flags[8].set_active(hidden);
        Self {
            fields,
            flags,
            plugin: std::array::from_fn(|_| gtk::Entry::new()),
            encoding: gtk::DropDown::from_strings(&[
                "UTF-8",
                "UTF-16",
                "Windows-1251",
                "DOS (CP866)",
            ]),
            kind: gtk::DropDown::from_strings(&["Все объекты", "Обычные файлы", "Каталоги"]),
            duplicates: gtk::DropDown::from_strings(&[
                "По имени",
                "По размеру",
                "По содержимому (SHA-256)",
            ]),
        }
    }

    fn query(&self, selected: &[PathBuf]) -> Result<Query, String> {
        let field = |i: usize| self.fields[i].text().to_string();
        let check = |i: usize| self.flags[i].is_active();
        let number = |i: usize| {
            let value = field(i);
            if value.trim().is_empty() {
                Ok(None)
            } else {
                value
                    .trim()
                    .parse::<u64>()
                    .map(Some)
                    .map_err(|_| format!("Введите целое число в поле «{}».", FIELD_LABELS[i]))
            }
        };
        let size = |i| -> Result<Option<u64>, String> {
            number(i)?
                .map(|value| {
                    value
                        .checked_mul(1024)
                        .ok_or("Размер слишком велик.".to_owned())
                })
                .transpose()
        };
        let age = |i| -> Result<Option<SystemTime>, String> {
            number(i)?
                .map(|value| {
                    value
                        .checked_mul(86400)
                        .and_then(|seconds| {
                            SystemTime::now().checked_sub(Duration::from_secs(seconds))
                        })
                        .ok_or("Возраст слишком велик.".to_owned())
                })
                .transpose()
        };
        let roots = if check(1) {
            selected.to_vec()
        } else {
            let path = PathBuf::from(field(1));
            if !path.is_absolute() {
                return Err("Укажите абсолютный путь к локальной папке.".into());
            }
            vec![path]
        };
        let since = [search::date(&field(6), false)?, age(8)?]
            .into_iter()
            .flatten()
            .max();
        let until = [search::date(&field(7), true)?, age(9)?]
            .into_iter()
            .flatten()
            .min();
        if since.zip(until).is_some_and(|(start, end)| start >= end) {
            return Err("Начало диапазона дат должно быть раньше окончания.".into());
        }
        let (min_size, max_size) = (size(4)?, size(5)?);
        if min_size.zip(max_size).is_some_and(|(min, max)| min > max) {
            return Err("Нижняя граница размера больше верхней.".into());
        }
        Ok(Query {
            roots,
            name: field(0),
            name_regex: check(0),
            depth: number(2)?.map(|value| value as usize),
            text: field(3),
            case: check(2),
            words: check(3),
            text_regex: check(4),
            hex: check(5),
            negate: check(6),
            encoding: self.encoding.selected(),
            archives: check(7),
            min_size,
            max_size,
            since,
            until,
            kind: self.kind.selected(),
            hidden: check(8),
            readonly: check(9),
            duplicates: if check(10) {
                self.duplicates.selected() + 1
            } else {
                0
            },
            plugin: crate::wdx::Filter::new(
                &self.plugin[0].text(),
                &self.plugin[1].text(),
                &self.plugin[2].text(),
            )?,
        })
    }

    fn values(&self) -> Vec<String> {
        self.fields
            .iter()
            .map(|value| value.text().to_string())
            .chain(
                self.flags
                    .iter()
                    .map(|value| u8::from(value.is_active()).to_string()),
            )
            .chain(
                [
                    self.encoding.selected(),
                    self.kind.selected(),
                    self.duplicates.selected(),
                ]
                .map(|v| v.to_string()),
            )
            .collect()
    }

    fn set_values(&self, values: &[String]) {
        for field in &self.plugin {
            field.set_text("");
        }
        let mut values = values.iter();
        for field in &self.fields {
            if let Some(value) = values.next() {
                field.set_text(value);
            }
        }
        for flag in &self.flags {
            if let Some(value) = values.next() {
                flag.set_active(value == "1" && flag.is_sensitive());
            }
        }
        for (selector, count) in [(&self.encoding, 4), (&self.kind, 3), (&self.duplicates, 3)] {
            if let Some(value) = values.next().and_then(|value| value.parse::<u32>().ok()) {
                selector.set_selected(value.min(count - 1));
            }
        }
    }
}

pub(super) fn open(state: &Rc<Commander>) {
    let Some(parent) = state.window.upgrade() else {
        return;
    };
    let i = state.active.get();
    let selected: Vec<_> = state.panes[i]
        .selected_files()
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    let folder = state.panes[i]
        .local_dir()
        .unwrap_or_else(|| state.home.clone());
    let form = Rc::new(Form::new(
        &path_label(&folder),
        !selected.is_empty(),
        state.hidden.is_active(),
    ));
    let dialog = gtk::Dialog::builder()
        .title("Поиск файлов")
        .transient_for(&parent)
        .modal(true)
        .default_width(790)
        .default_height(655)
        .build();
    let start = dialog.add_button("Начать поиск", gtk::ResponseType::Accept);
    start.add_css_class("suggested-action");
    let stop = dialog.add_button("Остановить", gtk::ResponseType::Other(1));
    stop.set_sensitive(false);
    dialog.add_button("Закрыть", gtk::ResponseType::Close);
    let notebook = gtk::Notebook::new();
    let basic = gtk::Box::new(gtk::Orientation::Vertical, 6);
    for (index, label) in FIELD_LABELS[..4].iter().enumerate() {
        basic.append(&row(label, &form.fields[index]));
    }
    for indices in [[0, 1, 8], [2, 3, 4], [5, 6, 7]] {
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        for index in indices {
            line.append(&form.flags[index]);
        }
        basic.append(&line);
    }
    basic.append(&row("Кодировка текста", &form.encoding));
    notebook.append_page(&page(&basic), Some(&gtk::Label::new(Some("Основное"))));
    let advanced = gtk::Box::new(gtk::Orientation::Vertical, 6);
    for (index, field) in form.fields.iter().enumerate().skip(4) {
        advanced.append(&row(FIELD_LABELS[index], field));
    }
    advanced.append(&row("Тип объекта", &form.kind));
    advanced.append(&form.flags[9]);
    advanced.append(&row("Группировать по", &form.duplicates));
    advanced.append(&form.flags[10]);
    notebook.append_page(
        &page(&advanced),
        Some(&gtk::Label::new(Some("Дополнительно"))),
    );
    let plugins = gtk::Box::new(gtk::Orientation::Vertical, 6);
    for (label, entry) in ["Путь к модулю WDX", "Имя поля", "Поле содержит"]
        .into_iter()
        .zip(&form.plugin)
    {
        plugins.append(&row(label, entry));
    }
    form.plugin[0].set_placeholder_text(Some("/home/user/plugins/exif.wdx"));
    form.plugin[1].set_placeholder_text(Some("Model"));
    let hint = gtk::Label::builder().xalign(0.0).wrap(true)
        .label("Выбирайте плагины из доверенных источников. Плагин выполняется с правами текущего пользователя.")
        .build();
    plugins.append(&hint);
    notebook.append_page(&page(&plugins), Some(&gtk::Label::new(Some("Плагины"))));
    let status = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .label("Двойной щелчок открывает папку результата.")
        .build();
    let templates = templates(state, &form, &status);
    notebook.append_page(
        &page(&templates),
        Some(&gtk::Label::new(Some("Шаблоны поиска"))),
    );
    let results = gtk::ListBox::new();
    results.add_css_class("boxed-list");
    results.set_selection_mode(gtk::SelectionMode::Multiple);
    results.set_activate_on_single_click(false);
    let weak = Rc::downgrade(state);
    let paths = Rc::new(std::cell::RefCell::new(Vec::<PathBuf>::new()));
    let entries = paths.clone();
    let window = dialog.downgrade();
    let reveal = Rc::new(move |row: i32, new_tab| {
        let Some(path) = entries.borrow().get(row as usize).cloned() else {
            return;
        };
        let (Some(state), Some(window)) = (weak.upgrade(), window.upgrade()) else {
            return;
        };
        if !state.can_navigate() {
            return;
        }
        let Some(parent) = path.parent() else { return };
        let location = Location::Local(parent.to_path_buf());
        state.reveal[i].replace(Some(path));
        if new_tab {
            if !super::preferences::open_in_tab(&state, i, location) {
                state.reveal[i].take();
                return;
            }
        } else {
            state.load(i, location);
        }
        window.close();
        state.focus_pane(i);
    });
    let activate = Rc::clone(&reveal);
    results.connect_row_activated(move |_, row| activate(row.index(), false));
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (label, new_tab) in [
        ("Показать в панели", false),
        ("Открыть в новой вкладке", true),
    ] {
        let button = gtk::Button::with_label(label);
        button.set_sensitive(false);
        let invoke = Rc::clone(&reveal);
        let list = results.downgrade();
        button.connect_clicked(move |_| {
            if let Some(list) = list.upgrade() {
                if let [row] = list.selected_rows().as_slice() {
                    invoke(row.index(), new_tab);
                }
            }
        });
        let weak = button.downgrade();
        results.connect_selected_rows_changed(move |list| {
            if let Some(button) = weak.upgrade() {
                button.set_sensitive(list.selected_rows().len() == 1);
            }
        });
        toolbar.append(&button);
    }
    let copy = gtk::Button::with_label("Скопировать пути");
    copy.set_sensitive(false);
    let weak = copy.downgrade();
    results.connect_selected_rows_changed(move |list| {
        if let Some(button) = weak.upgrade() {
            button.set_sensitive(!list.selected_rows().is_empty());
        }
    });
    let list_ref = results.downgrade();
    let entries = Rc::clone(&paths);
    copy.connect_clicked(move |_| {
        let Some(list) = list_ref.upgrade() else {
            return;
        };
        let entries = entries.borrow();
        let text = list
            .selected_rows()
            .into_iter()
            .filter_map(|row| entries.get(row.index() as usize))
            .map(|path| {
                path.to_str()
                    .filter(|text| !text.contains(['\n', '\r']))
                    .map_or_else(|| path_label(path), str::to_owned)
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            list.clipboard().set_text(&text);
        }
    });
    toolbar.append(&copy);
    let list = gtk::ScrolledWindow::builder()
        .min_content_height(140)
        .vexpand(true)
        .child(&results)
        .build();
    let area = dialog.content_area();
    area.append(&notebook);
    area.append(&status);
    area.append(&list);
    area.append(&toolbar);
    let running = Rc::new(std::cell::RefCell::new(None::<Arc<AtomicBool>>));
    let on_close = running.clone();
    dialog.connect_close_request(move |_| {
        if let Some(cancel) = on_close.borrow().as_ref() {
            cancel.store(true, Ordering::Relaxed);
        }
        glib::Propagation::Proceed
    });
    let weak_dialog = dialog.downgrade();
    dialog.connect_response(move |dialog, response| {
        match response {
            gtk::ResponseType::Accept => (),
            gtk::ResponseType::Other(1) => {
                if let Some(cancel) = running.borrow().as_ref() {
                    cancel.store(true, Ordering::Relaxed);
                }
                status.set_text("Останавливаю поиск…");
                return;
            }
            _ => {
                dialog.close();
                return;
            }
        }
        if running.borrow().is_some() {
            return;
        }
        let query = match form.query(&selected) {
            Ok(query) => query,
            Err(error) => {
                status.set_text(&error);
                return;
            }
        };
        while let Some(child) = results.first_child() {
            results.remove(&child);
        }
        paths.borrow_mut().clear();
        start.set_sensitive(false);
        stop.set_sensitive(true);
        status.set_text("Ищу файлы…");
        let cancel = Arc::new(AtomicBool::new(false));
        running.replace(Some(cancel.clone()));
        let (weak_dialog, status, results, paths, running, start, stop) = (
            weak_dialog.clone(),
            status.clone(),
            results.clone(),
            paths.clone(),
            running.clone(),
            start.clone(),
            stop.clone(),
        );
        glib::spawn_future_local(async move {
            let report = gio::spawn_blocking(move || search::run(query, &cancel)).await;
            running.replace(None);
            if weak_dialog
                .upgrade()
                .is_none_or(|dialog| !dialog.is_visible())
            {
                return;
            }
            start.set_sensitive(true);
            stop.set_sensitive(false);
            match report {
                Ok(Ok(report)) => {
                    status.set_text(&format!(
                        "Найдено: {}. Не прочитано: {}.{}{}",
                        report.paths.len(),
                        report.unread,
                        if report.cancelled {
                            " Поиск остановлен. Результаты неполные."
                        } else {
                            ""
                        },
                        if report.limited {
                            " Достигнут предел 10 000 совпадений."
                        } else {
                            ""
                        }
                    ));
                    for path in &report.paths {
                        let label = gtk::Label::builder()
                            .label(path_label(path))
                            .xalign(0.0)
                            .ellipsize(pango::EllipsizeMode::Middle)
                            .margin_top(4)
                            .margin_bottom(4)
                            .build();
                        results.append(&label);
                    }
                    paths.replace(report.paths);
                }
                Ok(Err(error)) => status.set_text(&error),
                Err(_) => status.set_text("Не удалось выполнить поиск."),
            }
        });
    });
    dialog.present();
}

fn templates(state: &Rc<Commander>, form: &Rc<Form>, status: &gtk::Label) -> gtk::Box {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let list = gtk::ComboBoxText::new();
    for name in state.preferences.settings.search_names() {
        list.append(Some(&name), &name);
    }
    page.append(&list);
    let name = gtk::Entry::builder()
        .placeholder_text("Имя шаблона")
        .build();
    page.append(&name);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (caption, op) in [("Загрузить", 0), ("Сохранить", 1), ("Удалить", 2)]
    {
        let button = gtk::Button::with_label(caption);
        let (weak, form, list, name, status) = (
            Rc::downgrade(state),
            form.clone(),
            list.clone(),
            name.clone(),
            status.clone(),
        );
        button.connect_clicked(move |_| {
            let Some(state) = weak.upgrade() else {
                return;
            };
            let settings = &state.preferences.settings;
            if op == 1 {
                let title = name.text().trim().to_owned();
                if title.is_empty() || title.len() > 80 {
                    status.set_text("Введите имя шаблона длиной до 80 байт.");
                    return;
                }
                settings.set_search(&title, Some(&form.values()));
            } else if let Some(title) = list.active_id() {
                if op == 0 {
                    form.set_values(&settings.search_values(&title));
                    name.set_text(&title);
                    return;
                }
                settings.set_search(&title, None);
            } else {
                return;
            }
            if let Err(error) = settings.save() {
                status.set_text(&error.to_string());
            } else {
                status.set_text("Шаблоны обновлены.");
            }
            list.remove_all();
            for name in settings.search_names() {
                list.append(Some(&name), &name);
            }
        });
        buttons.append(&button);
    }
    page.append(&buttons);
    page
}
