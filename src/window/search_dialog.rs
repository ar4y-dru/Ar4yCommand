use std::{
    cell::RefCell,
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
    locations::{Location, SearchResults},
    search::{
        self, NameMode, ObjectProperty, Query,
        templates::{Filter, Preset},
    },
};
use gtk::{gio, glib, pango, prelude::*};

mod templates;

const FIELD_LABELS: [&str; 10] = [
    "Имя файла или маска",
    "Папка поиска",
    "Глубина (пусто — без ограничения)",
    "Текст или HEX",
    "Размер от",
    "Размер до",
    "Изменён с (ГГГГ-ММ-ДД)",
    "Изменён по (ГГГГ-ММ-ДД)",
    "Не старше",
    "Старше",
];
const FLAGS: [&str; 10] = [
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
const SELECTED_ONLY: usize = 0;
const INCLUDE_HIDDEN: usize = 7;
const SIZE_UNITS: &[(&str, u64)] = &[
    ("киб", 1024),
    ("б", 1),
    ("миб", 1024 * 1024),
    ("гиб", 1024 * 1024 * 1024),
    ("kib", 1024),
    ("b", 1),
    ("mib", 1024 * 1024),
    ("gib", 1024 * 1024 * 1024),
];
const AGE_UNITS: &[(&str, u64)] = &[
    ("д", 86400),
    ("ч", 3600),
    ("мин", 60),
    ("d", 86400),
    ("h", 3600),
    ("min", 60),
];

fn quantity(value: &str, units: &[(&str, u64)]) -> Result<Option<u64>, ()> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let value = value.strip_prefix('+').unwrap_or(value);
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    let amount = value[..digits].parse::<u64>().map_err(|_| ())?;
    let unit = value[digits..].trim().to_lowercase();
    let scale = if unit.is_empty() {
        units[0].1
    } else {
        units.iter().find(|(key, _)| *key == unit).ok_or(())?.1
    };
    amount.checked_mul(scale).map(Some).ok_or(())
}

struct Form {
    fields: [gtk::Entry; 10],
    label: gtk::Entry,
    flags: [gtk::CheckButton; 10],
    name_mode: gtk::DropDown,
    encoding: gtk::DropDown,
    kind: gtk::DropDown,
    property: gtk::DropDown,
    duplicates: gtk::DropDown,
    plugin_path: gtk::Entry,
    plugin_field: gtk::ComboBoxText,
    plugin_operator: gtk::DropDown,
    plugin_value: gtk::Entry,
}

fn selected_wdx_kind(fields: &gtk::ComboBoxText) -> Option<u8> {
    fields.active_id()?.split_once('-')?.0.parse().ok()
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
        for (entry, label) in fields.iter().zip(FIELD_LABELS) {
            entry.update_property(&[gtk::accessible::Property::Label(crate::tr!(label))]);
        }
        fields[0].set_placeholder_text(Some(crate::tr!("Например *.rs")));
        fields[0].set_tooltip_text(Some(crate::tr!("В режиме списка: *.php;*.php? | *.bak")));
        fields[1].set_text(folder);
        for entry in &fields[4..6] {
            entry.set_placeholder_text(Some(crate::tr!("КиБ, если не указана единица")));
            entry.set_tooltip_text(Some(crate::tr!("Например: 256 КиБ, 20 МиБ или 0 Б")));
        }
        for entry in &fields[8..10] {
            entry.set_placeholder_text(Some(crate::tr!("Дни, если не указана единица")));
            entry.set_tooltip_text(Some(crate::tr!("Например: 10 мин, 2 ч или 1 д")));
        }
        let flags = FLAGS.map(|label| gtk::CheckButton::with_label(crate::tr!(label)));
        flags[SELECTED_ONLY].set_sensitive(selected);
        flags[INCLUDE_HIDDEN].set_active(hidden);
        let label = gtk::Entry::builder()
            .placeholder_text("#RRGGBB")
            .max_length(7)
            .build();
        label.update_property(&[gtk::accessible::Property::Label(crate::tr!(
            "Цветовая метка"
        ))]);
        Self {
            fields,
            label,
            flags,
            name_mode: gtk::DropDown::from_strings(&[
                crate::tr!("Текст или одна маска"),
                crate::tr!("Регулярное выражение"),
                crate::tr!("Список масок"),
            ]),
            plugin_path: gtk::Entry::new(),
            plugin_field: gtk::ComboBoxText::new(),
            plugin_operator: gtk::DropDown::from_strings(&[
                crate::tr!("Содержит"),
                crate::tr!("= (число)"),
                crate::tr!("≥ (число)"),
                crate::tr!("≤ (число)"),
            ]),
            plugin_value: gtk::Entry::new(),
            encoding: gtk::DropDown::from_strings(&[
                "UTF-8",
                "UTF-16",
                "Windows-1251",
                "DOS (CP866)",
            ]),
            kind: gtk::DropDown::from_strings(&[
                crate::tr!("Все объекты"),
                crate::tr!("Обычные файлы"),
                crate::tr!("Каталоги"),
            ]),
            property: gtk::DropDown::from_strings(&ObjectProperty::ALL.map(|mode| match mode {
                ObjectProperty::Any => crate::tr!("Любое"),
                ObjectProperty::Hidden => crate::tr!("Скрытый (имя с точки)"),
                ObjectProperty::EmptyDirectory => crate::tr!("Пустой каталог"),
                ObjectProperty::HardLink => crate::tr!("Жёсткая ссылка"),
                ObjectProperty::NotSymlink => crate::tr!("Не символическая ссылка"),
                ObjectProperty::UnreadableDirectory => crate::tr!("Каталог без доступа"),
            })),
            duplicates: gtk::DropDown::from_strings(&[
                crate::tr!("По имени"),
                crate::tr!("По размеру"),
                crate::tr!("По содержимому (SHA-256)"),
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
                value.trim().parse::<u64>().map(Some).map_err(|_| {
                    crate::trf!(
                        "Введите целое число в поле «{}».",
                        crate::tr!(FIELD_LABELS[i])
                    )
                })
            }
        };
        let size = |i| {
            quantity(&field(i), SIZE_UNITS).map_err(|()| {
                crate::trf!(
                    "Укажите допустимый размер в поле «{}» (КиБ, Б, МиБ или ГиБ).",
                    crate::tr!(FIELD_LABELS[i])
                )
            })
        };
        let now = SystemTime::now();
        let age = |i| -> Result<Option<SystemTime>, String> {
            quantity(&field(i), AGE_UNITS)
                .map_err(|()| {
                    crate::trf!(
                        "Укажите допустимый возраст в поле «{}» (д, ч или мин).",
                        crate::tr!(FIELD_LABELS[i])
                    )
                })?
                .map(|seconds| {
                    now.checked_sub(Duration::from_secs(seconds))
                        .ok_or(crate::tr!("Возраст слишком велик.").to_owned())
                })
                .transpose()
        };
        let selected_only = check(SELECTED_ONLY);
        let roots = if selected_only {
            selected.to_vec()
        } else {
            let path = PathBuf::from(field(1));
            if !path.is_absolute() {
                return Err(crate::tr!("Укажите абсолютный путь к локальной папке.").into());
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
            return Err(crate::tr!("Начало диапазона дат должно быть раньше окончания.").into());
        }
        let (min_size, max_size) = (size(4)?, size(5)?);
        if min_size.zip(max_size).is_some_and(|(min, max)| min > max) {
            return Err(crate::tr!("Нижняя граница размера больше верхней.").into());
        }
        let label_text = self.label.text();
        let label = if label_text.trim().is_empty() {
            None
        } else {
            Some(
                crate::files::normalize_label(&label_text)
                    .ok_or_else(|| crate::tr!("Введите цвет в формате #RRGGBB.").to_owned())?,
            )
        };
        Ok(Query {
            roots,
            omit_root_directory: !selected_only,
            name: field(0),
            name_mode: NameMode::from_index(self.name_mode.selected()),
            depth: number(2)?.map(|value| value as usize),
            text: field(3),
            case: check(1),
            words: check(2),
            text_regex: check(3),
            hex: check(4),
            negate: check(5),
            encoding: self.encoding.selected(),
            archives: check(6),
            min_size,
            max_size,
            since,
            until,
            kind: self.kind.selected(),
            property: ObjectProperty::from_index(self.property.selected()),
            label,
            hidden: check(INCLUDE_HIDDEN),
            readonly: check(8),
            duplicates: if check(9) {
                self.duplicates.selected() + 1
            } else {
                0
            },
            plugin: crate::wdx::Filter::new(
                &self.plugin_path.text(),
                self.plugin_field
                    .active_text()
                    .as_deref()
                    .zip(selected_wdx_kind(&self.plugin_field)),
                &self.plugin_value.text(),
                self.plugin_operator.selected(),
            )?,
        })
    }

    fn values(&self) -> Vec<String> {
        self.fields
            .iter()
            .map(|value| value.text().to_string())
            // The first ten fields are followed by the old regex flag (0/1).
            // Its new value 2 selects mask lists without moving legacy fields.
            .chain(std::iter::once(self.name_mode.selected().to_string()))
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
                    self.property.selected(),
                ]
                .map(|v| v.to_string()),
            )
            .chain(std::iter::once(self.label.text().to_string()))
            .collect()
    }

    fn set_values(&self, values: &[String]) {
        self.clear_plugin();
        let mut values = values.iter();
        for field in &self.fields {
            field.set_text(values.next().map_or("", String::as_str));
        }
        let selected = |value: Option<&String>, count| {
            value
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|&v| v < count)
                .unwrap_or(0)
        };
        self.name_mode.set_selected(selected(values.next(), 3));
        for flag in &self.flags {
            flag.set_active(values.next().is_some_and(|value| value == "1") && flag.is_sensitive());
        }
        for (selector, count) in [
            (&self.encoding, 4),
            (&self.kind, 3),
            (&self.duplicates, 3),
            (&self.property, ObjectProperty::ALL.len() as u32),
        ] {
            selector.set_selected(selected(values.next(), count));
        }
        self.label
            .set_text(values.next().map_or("", String::as_str));
    }

    fn clear_plugin(&self) {
        self.plugin_path.set_text("");
        self.plugin_field.remove_all();
        self.plugin_operator.set_selected(0);
        self.plugin_value.set_text("");
    }

    fn set_preset(&self, preset: Preset) {
        self.clear_plugin();
        self.fields[0].set_text(preset.masks);
        self.name_mode.set_selected(if preset.masks.is_empty() {
            NameMode::Text
        } else {
            NameMode::Masks
        } as u32);
        // Keep the search scope: current folder, depth, selection and visibility.
        for field in &self.fields[3..] {
            field.set_text("");
        }
        self.label.set_text("");
        for (index, flag) in self.flags.iter().enumerate() {
            if !matches!(index, SELECTED_ONLY | INCLUDE_HIDDEN) {
                flag.set_active(false);
            }
        }
        self.encoding.set_selected(0);
        self.kind.set_selected(0);
        self.duplicates.set_selected(0);
        self.property.set_selected(ObjectProperty::Any as u32);
        match preset.filter {
            Filter::Files => self.kind.set_selected(1),
            Filter::Directories => self.kind.set_selected(2),
            Filter::Property(property) => {
                self.property.set_selected(property as u32);
                match property {
                    ObjectProperty::HardLink => self.kind.set_selected(1),
                    ObjectProperty::EmptyDirectory | ObjectProperty::UnreadableDirectory => {
                        self.kind.set_selected(2);
                    }
                    _ => (),
                }
            }
            Filter::MinimumSize(bytes) => {
                self.kind.set_selected(1);
                self.fields[4].set_text(&crate::trf!("{bytes} Б", bytes = bytes));
            }
            Filter::MaximumSize(bytes) => {
                self.kind.set_selected(1);
                self.fields[5].set_text(&crate::trf!("{bytes} Б", bytes = bytes));
            }
            Filter::Recent(age) => self.fields[8].set_text(age),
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
        .title(crate::tr!("Поиск файлов"))
        .transient_for(&parent)
        .modal(true)
        .default_width(790)
        .default_height(655)
        .build();
    let start = dialog.add_button(crate::tr!("Начать поиск"), gtk::ResponseType::Accept);
    start.add_css_class("suggested-action");
    let stop = dialog.add_button(crate::tr!("Остановить"), gtk::ResponseType::Other(1));
    stop.set_sensitive(false);
    dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
    let notebook = gtk::Notebook::new();
    let basic = gtk::Box::new(gtk::Orientation::Vertical, 6);
    for (index, label) in FIELD_LABELS[..4].iter().enumerate() {
        basic.append(&row(crate::tr!(label), &form.fields[index]));
        if index == 0 {
            basic.append(&row(crate::tr!("Режим имени"), &form.name_mode));
        }
    }
    for indices in [&[SELECTED_ONLY, INCLUDE_HIDDEN][..], &[1, 2, 3], &[4, 5, 6]] {
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        for &index in indices {
            line.append(&form.flags[index]);
        }
        basic.append(&line);
    }
    basic.append(&row(crate::tr!("Кодировка текста"), &form.encoding));
    notebook.append_page(
        &page(&basic),
        Some(&gtk::Label::new(Some(crate::tr!("Основное")))),
    );
    let advanced = gtk::Box::new(gtk::Orientation::Vertical, 6);
    for (index, field) in form.fields.iter().enumerate().skip(4) {
        advanced.append(&row(crate::tr!(FIELD_LABELS[index]), field));
    }
    advanced.append(&row(crate::tr!("Тип объекта"), &form.kind));
    advanced.append(&row(crate::tr!("Свойство объекта"), &form.property));
    advanced.append(&row(crate::tr!("Цветовая метка"), &form.label));
    advanced.append(&form.flags[8]);
    advanced.append(&row(crate::tr!("Группировать по"), &form.duplicates));
    advanced.append(&form.flags[9]);
    notebook.append_page(
        &page(&advanced),
        Some(&gtk::Label::new(Some(crate::tr!("Дополнительно")))),
    );
    notebook.append_page(
        &page(&plugins(state, &form)),
        Some(&gtk::Label::new(Some(crate::tr!("Плагины")))),
    );
    let status = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .label(crate::tr!("Двойной щелчок открывает папку результата."))
        .build();
    let templates = templates::build(state, &form, &status, &notebook);
    notebook.append_page(
        &templates,
        Some(&gtk::Label::new(Some(crate::tr!("Шаблоны поиска")))),
    );
    let labels = gtk::StringList::new(&[]);
    let result_colors = Rc::new(RefCell::new(Vec::<Option<String>>::new()));
    let selection = gtk::MultiSelection::new(Some(labels.clone()));
    let results = gtk::ListView::new(
        Some(selection.clone()),
        Some(result_factory(result_colors.clone())),
    );
    results.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Результаты поиска"
    ))]);
    results.add_css_class("boxed-list");
    results.set_single_click_activate(false);
    let weak = Rc::downgrade(state);
    let found = Rc::new(RefCell::new(None::<Arc<SearchResults>>));
    let entries = found.clone();
    let window = dialog.downgrade();
    let reveal = Rc::new(move |row: u32, new_tab| {
        let Some(path) = entries
            .borrow()
            .as_ref()
            .and_then(|report| report.paths.get(row as usize))
            .cloned()
        else {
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
            state.navigate(i, location);
        }
        window.close();
        state.focus_pane(i);
    });
    let activate = Rc::clone(&reveal);
    results.connect_activate(move |_, row| activate(row, false));
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (label, new_tab) in [
        (crate::tr!("Показать в панели"), false),
        (crate::tr!("Открыть в новой вкладке"), true),
    ] {
        let button = gtk::Button::with_label(label);
        button.set_sensitive(false);
        let invoke = Rc::clone(&reveal);
        let selected = selection.clone();
        button.connect_clicked(move |_| {
            let rows = selected.selection();
            if rows.size() == 1 {
                invoke(rows.minimum(), new_tab);
            }
        });
        enable_for_selection(&button, &selection, |count| count == 1);
        toolbar.append(&button);
    }
    let copy = gtk::Button::with_label(crate::tr!("Скопировать пути"));
    copy.set_sensitive(false);
    enable_for_selection(&copy, &selection, |count| count != 0);
    let list_ref = results.downgrade();
    let entries = found.clone();
    copy.connect_clicked(move |_| {
        let Some(list) = list_ref.upgrade() else {
            return;
        };
        let selected = selection.selection();
        let Some((rest, first)) = gtk::BitsetIter::init_first(&selected) else {
            return;
        };
        let entries = entries.borrow();
        let Some(report) = entries.as_ref() else {
            return;
        };
        let text = std::iter::once(first)
            .chain(rest)
            .filter_map(|row| report.paths.get(row as usize))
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
    let feed = gtk::Button::with_label(crate::tr!("Все результаты в панель"));
    feed.set_sensitive(false);
    let weak_state = Rc::downgrade(state);
    let window = dialog.downgrade();
    let feed_results = found.clone();
    feed.connect_clicked(move |_| {
        let (Some(state), Some(window)) = (weak_state.upgrade(), window.upgrade()) else {
            return;
        };
        let Some(results) = feed_results.borrow().clone() else {
            return;
        };
        if super::preferences::open_in_tab(&state, i, Location::Results(results)) {
            window.close();
            state.focus_pane(i);
        }
    });
    toolbar.append(&feed);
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
    let running = Rc::new(RefCell::new(None::<Arc<AtomicBool>>));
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
                status.set_text(crate::tr!("Останавливаю поиск…"));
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
        found.take();
        result_colors.borrow_mut().clear();
        labels.splice(0, labels.n_items(), &[]);
        feed.set_sensitive(false);
        start.set_sensitive(false);
        stop.set_sensitive(true);
        status.set_text(crate::tr!("Ищу файлы…"));
        let cancel = Arc::new(AtomicBool::new(false));
        running.replace(Some(cancel.clone()));
        let (weak_dialog, status, labels, result_colors, found, running, start, stop, feed, folder) = (
            weak_dialog.clone(),
            status.clone(),
            labels.clone(),
            result_colors.clone(),
            found.clone(),
            running.clone(),
            start.clone(),
            stop.clone(),
            feed.clone(),
            folder.clone(),
        );
        glib::spawn_future_local(async move {
            let report = gio::spawn_blocking(move || {
                let root = query.roots.first().map_or(folder, |root| {
                    if root.is_dir() {
                        root.clone()
                    } else {
                        root.parent().unwrap_or(root).to_owned()
                    }
                });
                let report = search::run(query, &cancel)?;
                let labels = report
                    .paths
                    .iter()
                    .map(|path| path_label(path))
                    .collect::<Vec<_>>();
                let colors = report
                    .paths
                    .iter()
                    .map(|path| crate::files::read_label_path(path))
                    .collect::<Vec<_>>();
                Ok::<_, String>((report, root, labels, colors))
            })
            .await;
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
                Ok(Ok((report, root, text, colors))) => {
                    status.set_text(&crate::trf!(
                        "Найдено: {}. Не прочитано: {}.{}{}",
                        report.paths.len(),
                        report.unread,
                        if report.cancelled {
                            crate::tr!(" Поиск остановлен. Результаты неполные.")
                        } else {
                            ""
                        },
                        if report.limited {
                            crate::tr!(" Достигнут предел 10 000 совпадений.")
                        } else {
                            ""
                        }
                    ));
                    let strings: Vec<_> = text.iter().map(String::as_str).collect();
                    *result_colors.borrow_mut() = colors;
                    if !strings.is_empty() {
                        found.replace(Some(Arc::new(SearchResults {
                            root,
                            paths: report.paths,
                        })));
                    }
                    labels.splice(0, 0, &strings);
                    feed.set_sensitive(!strings.is_empty());
                }
                Ok(Err(error)) => status.set_text(&error),
                Err(_) => status.set_text(crate::tr!("Не удалось выполнить поиск.")),
            }
        });
    });
    dialog.present();
}

fn result_factory(colors: Rc<RefCell<Vec<Option<String>>>>) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let marker = gtk::Box::new(gtk::Orientation::Vertical, 0);
        marker.add_css_class("label-marker");
        marker.set_halign(gtk::Align::Center);
        marker.set_valign(gtk::Align::Center);
        let label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::Middle)
            .margin_top(4)
            .margin_bottom(4)
            .build();
        row.append(&marker);
        row.append(&label);
        item.set_child(Some(&row));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let row = item.child().and_downcast::<gtk::Box>().unwrap();
        let marker = row.first_child().and_downcast::<gtk::Box>().unwrap();
        let label = row.last_child().and_downcast::<gtk::Label>().unwrap();
        let path = item.item().and_downcast::<gtk::StringObject>().unwrap();
        label.set_text(&path.string());
        let color = colors
            .borrow()
            .get(item.position() as usize)
            .cloned()
            .flatten();
        super::labels::apply_color(&marker, color.as_deref());
        marker.set_visible(color.is_some());
    });
    factory
}

fn enable_for_selection(
    button: &gtk::Button,
    selection: &gtk::MultiSelection,
    enabled: fn(u64) -> bool,
) {
    let weak = button.downgrade();
    let update = move |selection: &gtk::MultiSelection| {
        if let Some(button) = weak.upgrade() {
            button.set_sensitive(enabled(selection.selection().size()));
        }
    };
    let on_selection = update.clone();
    selection.connect_selection_changed(move |selection, _, _| on_selection(selection));
    // GtkSelectionModel need not signal selection-changed for removed items.
    selection.connect_items_changed(move |selection, _, _, _| update(selection));
}

fn plugins(state: &Rc<Commander>, form: &Rc<Form>) -> gtk::Box {
    let panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let saved = gtk::ComboBoxText::new();
    let path = form.plugin_path.clone();
    let fields = form.plugin_field.clone();
    let operator = form.plugin_operator.clone();
    let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
    for plugin in state.preferences.settings.wdx_plugins() {
        saved.append(Some(&plugin), &plugin);
    }
    let selected_path = path.clone();
    saved.connect_changed(move |saved| {
        if let Some(plugin) = saved.active_id() {
            selected_path.set_text(&plugin);
        }
    });
    path.set_placeholder_text(Some("/home/user/plugins/exif.wdx"));
    let list = fields.clone();
    path.connect_changed(move |_| list.remove_all());
    operator.set_sensitive(false);
    let comparison = operator.clone();
    fields.connect_changed(move |fields| {
        let numeric = selected_wdx_kind(fields).is_some_and(crate::wdx::is_numeric);
        comparison.set_sensitive(numeric);
        if !numeric {
            comparison.set_selected(0);
        }
    });
    let load = gtk::Button::with_label(crate::tr!("Загрузить поля"));
    let remove = gtk::Button::with_label(crate::tr!("Забыть плагин"));
    let saved_plugins = saved.clone();
    let feedback = status.clone();
    let weak = Rc::downgrade(state);
    remove.connect_clicked(move |_| {
        let (Some(state), Some(plugin)) = (weak.upgrade(), saved_plugins.active_id()) else {
            return;
        };
        let settings = &state.preferences.settings;
        let mut plugins = settings.wdx_plugins();
        plugins.retain(|path| path != plugin.as_str());
        settings.set_wdx_plugins(&plugins);
        if let Err(error) = settings.save() {
            feedback.set_text(&error.to_string());
        }
        saved_plugins.remove_all();
        for plugin in plugins {
            saved_plugins.append(Some(&plugin), &plugin);
        }
    });
    let feedback = status.clone();
    let combo = saved.clone();
    let path_for_read = path.clone();
    let list = fields.clone();
    let weak = Rc::downgrade(state);
    load.connect_clicked(move |button| {
        let plugin = path_for_read.text().trim().to_owned();
        feedback.set_text(crate::tr!("Читаю поля…"));
        button.set_sensitive(false);
        let (button, list, path, status, saved, state) = (
            button.downgrade(),
            list.downgrade(),
            path_for_read.downgrade(),
            feedback.downgrade(),
            combo.downgrade(),
            weak.clone(),
        );
        glib::spawn_future_local(async move {
            let source = plugin.clone();
            let result =
                gio::spawn_blocking(move || crate::wdx::fields(&source, &AtomicBool::new(false)))
                    .await;
            let (Some(button), Some(list), Some(path), Some(status), Some(saved), Some(state)) = (
                button.upgrade(),
                list.upgrade(),
                path.upgrade(),
                status.upgrade(),
                saved.upgrade(),
                state.upgrade(),
            ) else {
                return;
            };
            button.set_sensitive(true);
            if path.text().trim() != plugin {
                status.set_text("");
                return;
            }
            let fields = match result {
                Ok(Ok(fields)) => fields,
                Ok(Err(error)) => {
                    status.set_text(&error);
                    return;
                }
                Err(_) => {
                    status.set_text(crate::tr!("Не удалось прочитать список полей."));
                    return;
                }
            };
            list.remove_all();
            for (index, field) in fields.iter().enumerate() {
                list.append(Some(&format!("{}-{index}", field.kind)), &field.name);
            }
            list.set_active(Some(0));
            let settings = &state.preferences.settings;
            let mut plugins = settings.wdx_plugins();
            status.set_text("");
            if !plugins.contains(&plugin) && plugins.len() < 32 {
                plugins.push(plugin.clone());
                settings.set_wdx_plugins(&plugins);
                saved.append(Some(&plugin), &plugin);
                if let Err(error) = settings.save() {
                    status.set_text(&error.to_string());
                }
            }
        });
    });
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.append(&load);
    buttons.append(&remove);
    panel.append(&row(crate::tr!("Сохранённые плагины"), &saved));
    panel.append(&row(crate::tr!("Путь к модулю WDX"), &path));
    panel.append(&buttons);
    panel.append(&row(crate::tr!("Поле"), &fields));
    panel.append(&row(crate::tr!("Сравнение"), &operator));
    panel.append(&row(crate::tr!("Значение"), &form.plugin_value));
    panel.append(&status);
    let hint = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .label(crate::tr!(
            "Загружайте только доверенные плагины. Они выполняются с вашими правами."
        ))
        .build();
    panel.append(&hint);
    panel
}

#[cfg(test)]
mod tests {
    use super::{AGE_UNITS, SIZE_UNITS, quantity};

    #[test]
    fn search_quantities_keep_legacy_defaults_and_accept_native_preset_units() {
        assert_eq!(quantity("", SIZE_UNITS), Ok(None));
        assert_eq!(quantity(" 12 ", SIZE_UNITS), Ok(Some(12 * 1024)));
        assert_eq!(quantity("0 Б", SIZE_UNITS), Ok(Some(0)));
        assert_eq!(
            quantity("4 ГиБ", SIZE_UNITS),
            Ok(Some(4 * 1024 * 1024 * 1024))
        );
        assert_eq!(quantity("4294967297 Б", SIZE_UNITS), Ok(Some(4294967297)));
        assert_eq!(quantity("1", AGE_UNITS), Ok(Some(86400)));
        assert_eq!(quantity("2 Ч", AGE_UNITS), Ok(Some(7200)));
        assert_eq!(quantity("10 мин", AGE_UNITS), Ok(Some(600)));
        for invalid in ["-1", "10 cats", "5.5", "1 2", "18446744073709551615 ГиБ"] {
            assert!(quantity(invalid, SIZE_UNITS).is_err(), "{invalid}");
        }
    }
}
