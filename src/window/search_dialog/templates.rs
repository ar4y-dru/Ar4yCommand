use std::{cell::RefCell, rc::Rc};

use gtk::{pango, prelude::*};

use super::{Commander, Form};
use crate::{search::templates::catalog, settings::Settings};

pub(super) fn build(
    state: &Rc<Commander>,
    form: &Rc<Form>,
    status: &gtk::Label,
    notebook: &gtk::Notebook,
) -> gtk::Box {
    let page = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    page.set_margin_top(12);
    page.set_margin_bottom(12);
    page.set_margin_start(16);
    page.set_margin_end(16);
    page.append(&built_in(form, status, notebook));
    page.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    page.append(&personal(state, form, status));
    page
}

fn heading(label: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(label)
        .xalign(0.0)
        .css_classes(["heading"])
        .build()
}

fn built_in(form: &Rc<Form>, status: &gtk::Label, notebook: &gtk::Notebook) -> gtk::Box {
    let panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
    panel.set_hexpand(true);
    panel.append(&heading(crate::tr!("Встроенные шаблоны PowerUser")));

    let search = gtk::SearchEntry::builder()
        .placeholder_text(crate::tr!("Фильтр по названию, категории или маске"))
        .build();
    search.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Фильтр шаблонов PowerUser"
    ))]);
    panel.append(&search);

    let presets = Rc::new(catalog());
    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_activate_on_single_click(false);
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Шаблоны PowerUser"
    ))]);
    list.set_placeholder(Some(
        &gtk::Label::builder()
            .label(crate::tr!("Нет подходящих шаблонов"))
            .margin_top(12)
            .margin_bottom(12)
            .css_classes(["dim-label"])
            .build(),
    ));
    for preset in presets.iter() {
        list.append(
            &gtk::Label::builder()
                .label(preset.display_name())
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .margin_start(10)
                .margin_end(10)
                .margin_top(3)
                .margin_bottom(3)
                .build(),
        );
    }
    let groups = presets.clone();
    list.set_header_func(move |row, previous| {
        let category = groups[row.index() as usize].category;
        if previous.is_some_and(|row| groups[row.index() as usize].category == category) {
            row.set_header(gtk::Widget::NONE);
        } else {
            let header = heading(groups[row.index() as usize].display_category());
            header.add_css_class("dim-label");
            header.set_margin_top(6);
            header.set_margin_bottom(2);
            header.set_margin_start(10);
            row.set_header(Some(&header));
        }
    });
    let viewport = gtk::ScrolledWindow::builder()
        .min_content_height(130)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&list)
        .build();
    panel.append(&viewport);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let apply = gtk::Button::with_label(crate::tr!("Применить шаблон"));
    apply.set_sensitive(false);
    let detail = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["dim-label"])
        .build();
    actions.append(&apply);
    actions.append(&detail);
    panel.append(&actions);

    let entries = presets.clone();
    let button = apply.downgrade();
    list.connect_row_selected(move |_, row| {
        if let Some(button) = button.upgrade() {
            button.set_sensitive(row.is_some());
        }
        let description = row.map(|row| entries[row.index() as usize].display_description());
        detail.set_text(description.as_deref().unwrap_or_default());
        detail.set_tooltip_text(description.as_deref());
    });

    let keys: Vec<_> = presets
        .iter()
        .map(|p| {
            format!(
                "{} {} {} {} {} {} {} {}",
                p.category,
                crate::tr!(p.category),
                p.name,
                crate::tr!(p.name),
                p.masks,
                p.note,
                crate::tr!(p.note),
                p.display_description()
            )
            .to_lowercase()
        })
        .collect();
    let terms = Rc::new(RefCell::new(Vec::<String>::new()));
    let needle = terms.clone();
    list.set_filter_func(move |row| {
        let key = &keys[row.index() as usize];
        needle.borrow().iter().all(|term| key.contains(term))
    });
    let weak_list = list.downgrade();
    let adjustment = viewport.vadjustment();
    search.connect_changed(move |entry| {
        let Some(list) = weak_list.upgrade() else {
            return;
        };
        terms.replace(
            entry
                .text()
                .to_lowercase()
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        );
        list.unselect_all();
        list.invalidate_filter();
        adjustment.set_value(adjustment.lower());
        let first_match = (0..)
            .map_while(|index| list.row_at_index(index))
            .find(|row| row.is_child_visible());
        list.select_row(first_match.as_ref());
    });

    let (form, status, notebook) = (form.clone(), status.clone(), notebook.downgrade());
    let use_preset = Rc::new(move |row: &gtk::ListBoxRow| {
        if !row.is_child_visible() {
            return;
        }
        let preset = presets[row.index() as usize];
        form.set_preset(preset);
        status.set_text(&crate::trf!("Применён шаблон «{}».", preset.display_name()));
        if let Some(notebook) = notebook.upgrade() {
            notebook.set_current_page(Some(0));
        }
    });
    let on_row = use_preset.clone();
    list.connect_row_activated(move |_, row| on_row(row));
    let weak_list = list.downgrade();
    let on_click = use_preset.clone();
    apply.connect_clicked(move |_| {
        if let Some(row) = weak_list.upgrade().and_then(|list| list.selected_row()) {
            on_click(&row);
        }
    });
    let weak_list = list.downgrade();
    search.connect_activate(move |_| {
        if let Some(row) = weak_list.upgrade().and_then(|list| list.selected_row()) {
            use_preset(&row);
        }
    });
    list.select_row(list.row_at_index(0).as_ref());
    panel
}

fn refresh(list: &gtk::ComboBoxText, settings: &Settings, select: Option<&str>) {
    list.remove_all();
    let names = settings.search_names();
    for name in &names {
        list.append(Some(name), name);
    }
    list.set_sensitive(!names.is_empty());
    if !select.is_some_and(|name| list.set_active_id(Some(name))) && !names.is_empty() {
        list.set_active(Some(0));
    }
}

fn personal(state: &Rc<Commander>, form: &Rc<Form>, status: &gtk::Label) -> gtk::Box {
    let panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
    panel.set_width_request(230);
    panel.append(&heading(crate::tr!("Мои шаблоны")));
    let list = gtk::ComboBoxText::new();
    list.update_property(&[gtk::accessible::Property::Label(crate::tr!("Мои шаблоны"))]);
    for cell in list.cells() {
        if let Ok(text) = cell.downcast::<gtk::CellRendererText>() {
            text.set_max_width_chars(26);
            text.set_ellipsize(pango::EllipsizeMode::End);
        }
    }
    panel.append(&list);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let load = gtk::Button::with_label(crate::tr!("Загрузить"));
    let remove = gtk::Button::with_label(crate::tr!("Удалить"));
    load.set_sensitive(false);
    remove.set_sensitive(false);
    buttons.append(&load);
    buttons.append(&remove);
    panel.append(&buttons);

    let name = gtk::Entry::builder()
        .placeholder_text(crate::tr!("Имя шаблона"))
        .build();
    name.update_property(&[gtk::accessible::Property::Label(crate::tr!("Имя шаблона"))]);
    let save = gtk::Button::with_label(crate::tr!("Сохранить"));
    let hint = gtk::Label::builder()
        .label(crate::tr!(
            "Сохраните текущие условия поиска под своим именем."
        ))
        .xalign(0.0)
        .wrap(true)
        .max_width_chars(26)
        .margin_top(8)
        .css_classes(["dim-label"])
        .build();
    panel.append(&hint);
    panel.append(&name);
    save.set_halign(gtk::Align::Start);
    panel.append(&save);

    list.connect_changed({
        let (load, remove) = (load.downgrade(), remove.downgrade());
        move |list| {
            let active = list.active_id();
            list.set_tooltip_text(active.as_deref());
            if let (Some(load), Some(remove)) = (load.upgrade(), remove.upgrade()) {
                load.set_sensitive(active.is_some());
                remove.set_sensitive(active.is_some());
            }
        }
    });
    refresh(&list, &state.preferences.settings, None);

    let weak_state = Rc::downgrade(state);
    let selected = list.clone();
    let (form_to_load, name_to_load, feedback) = (form.clone(), name.clone(), status.clone());
    load.connect_clicked(move |_| {
        if let (Some(state), Some(title)) = (weak_state.upgrade(), selected.active_id()) {
            form_to_load.set_values(&state.preferences.settings.search_values(&title));
            name_to_load.set_text(&title);
            feedback.set_text(&crate::trf!("Загружен шаблон «{title}».", title = title));
        }
    });

    let weak_state = Rc::downgrade(state);
    let selected = list.clone();
    let feedback = status.clone();
    remove.connect_clicked(move |_| {
        let (Some(state), Some(title)) = (weak_state.upgrade(), selected.active_id()) else {
            return;
        };
        let settings = &state.preferences.settings;
        settings.set_search(&title, None);
        report_save(settings, &feedback, crate::tr!("Личный шаблон удалён."));
        refresh(&selected, settings, None);
    });

    let weak_state = Rc::downgrade(state);
    let (form, feedback) = (form.clone(), status.clone());
    save.connect_clicked(move |_| {
        let Some(state) = weak_state.upgrade() else {
            return;
        };
        let title = name.text();
        let title = title.trim();
        if title.is_empty() || title.len() > 80 || title.chars().any(char::is_control) {
            feedback.set_text(crate::tr!(
                "Введите имя шаблона: до 80 байт, без управляющих символов."
            ));
            return;
        }
        let settings = &state.preferences.settings;
        settings.set_search(title, Some(&form.values()));
        report_save(settings, &feedback, crate::tr!("Личный шаблон сохранён."));
        refresh(&list, settings, Some(title));
    });
    panel
}

fn report_save(settings: &Settings, status: &gtk::Label, success: &str) {
    match settings.save() {
        Ok(()) => status.set_text(success),
        Err(error) => status.set_text(&error.to_string()),
    }
}
