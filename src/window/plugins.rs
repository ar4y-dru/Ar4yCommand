use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    path::{Path, PathBuf},
    rc::Rc,
};

use gtk::{gio, glib, pango, prelude::*};

use super::Commander;
use crate::plugins::{self, Plugin};

#[derive(Clone)]
struct CatalogEntry {
    plugin: Plugin,
    source: String,
}

struct PluginDialogUi {
    sources: gtk::Box,
    source_entry: gtk::Entry,
    source_feedback: gtk::Label,
    catalog: gtk::Box,
    catalog_status: gtk::Label,
    refresh: gtk::Button,
    entries: RefCell<Vec<CatalogEntry>>,
    generation: Cell<u64>,
}

pub(super) fn open(state: &Rc<Commander>) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("Менеджер плагинов"))
        .transient_for(&window)
        .modal(true)
        .default_width(820)
        .default_height(680)
        .build();
    dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
    dialog.set_default_response(gtk::ResponseType::Close);
    dialog.connect_response(|dialog, _| dialog.close());

    let content = dialog.content_area();
    content.set_spacing(10);
    content.set_margin_top(14);
    content.set_margin_bottom(14);
    content.set_margin_start(16);
    content.set_margin_end(16);

    let warning = gtk::Label::builder()
        .label(crate::tr!(
            "Плагины WDX выполняются с правами пользователя. Устанавливайте только доверенные пакеты из проверенных источников. Каждый пакет проверяется по SHA-256, но контрольная сумма подтверждает целостность, а не безопасность."
        ))
        .wrap(true)
        .xalign(0.0)
        .build();
    warning.add_css_class("dim-label");
    content.append(&warning);

    let source_heading = gtk::Label::builder()
        .label(crate::tr!("Источники каталогов (HTTPS)"))
        .xalign(0.0)
        .build();
    source_heading.add_css_class("heading");
    content.append(&source_heading);

    let sources = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.append(&sources);

    let add_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let source_entry = gtk::Entry::builder()
        .placeholder_text("https://example.org/plugins.json")
        .hexpand(true)
        .build();
    source_entry.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "HTTPS-адрес каталога плагинов"
    ))]);
    let add = gtk::Button::with_label(crate::tr!("Добавить источник"));
    add.add_css_class("suggested-action");
    add_row.append(&source_entry);
    add_row.append(&add);
    content.append(&add_row);

    let source_feedback = gtk::Label::builder()
        .label(crate::tr!(
            "Поддерживаются до 16 HTTPS-источников. Адреса с логином, паролем или фрагментом запрещены."
        ))
        .wrap(true)
        .xalign(0.0)
        .build();
    source_feedback.add_css_class("dim-label");
    content.append(&source_feedback);

    let catalog_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let catalog_heading = gtk::Label::builder()
        .label(crate::tr!("Доступные WDX-плагины"))
        .xalign(0.0)
        .hexpand(true)
        .build();
    catalog_heading.add_css_class("heading");
    let refresh = gtk::Button::with_label(crate::tr!("Загрузить каталог"));
    catalog_header.append(&catalog_heading);
    catalog_header.append(&refresh);
    content.append(&catalog_header);

    let catalog_status = gtk::Label::builder()
        .label(crate::tr!("Добавьте источник и загрузите каталог."))
        .wrap(true)
        .xalign(0.0)
        .build();
    catalog_status.add_css_class("dim-label");
    content.append(&catalog_status);

    let catalog = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .min_content_height(260)
        .child(&catalog)
        .build();
    content.append(&scroller);

    let ui = Rc::new(PluginDialogUi {
        sources,
        source_entry: source_entry.clone(),
        source_feedback: source_feedback.clone(),
        catalog,
        catalog_status,
        refresh: refresh.clone(),
        entries: RefCell::new(Vec::new()),
        generation: Cell::new(0),
    });
    render_sources(&ui, state);

    {
        let weak_ui = Rc::downgrade(&ui);
        let weak_state = Rc::downgrade(state);
        add.connect_clicked(move |_| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            let value = ui.source_entry.text().trim().to_owned();
            if let Err(error) = plugins::valid_source_url(&value) {
                ui.source_feedback.set_text(&error);
                return;
            }
            let mut sources = state.preferences.settings.plugin_sources();
            if sources.iter().any(|source| source == &value) {
                ui.source_feedback
                    .set_text(crate::tr!("Этот источник уже добавлен."));
                return;
            }
            if sources.len() >= plugins::MAX_SOURCES {
                ui.source_feedback.set_text(&crate::trf!(
                    "Можно добавить не более {count} источников.",
                    count = plugins::MAX_SOURCES
                ));
                return;
            }
            sources.push(value);
            state.preferences.settings.set_plugin_sources(&sources);
            match state.preferences.settings.save() {
                Ok(()) => {
                    ui.source_entry.set_text("");
                    render_sources(&ui, &state);
                    ui.source_feedback.set_text(crate::tr!(
                        "Источник добавлен. Нажмите «Загрузить каталог»."
                    ));
                }
                Err(error) => {
                    ui.source_feedback.set_text(&crate::trf!(
                        "Не удалось сохранить источники: {error}",
                        error = error
                    ));
                }
            }
        });
    }

    {
        let weak_ui = Rc::downgrade(&ui);
        let weak_state = Rc::downgrade(state);
        refresh.connect_clicked(move |_| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            refresh_catalog(&ui, &state);
        });
    }

    dialog.present();
}

fn render_sources(ui: &Rc<PluginDialogUi>, state: &Rc<Commander>) {
    clear_box(&ui.sources);
    let sources = state.preferences.settings.plugin_sources();
    if sources.is_empty() {
        let empty = gtk::Label::builder()
            .label(crate::tr!("Источники пока не добавлены."))
            .xalign(0.0)
            .build();
        empty.add_css_class("dim-label");
        ui.sources.append(&empty);
        return;
    }
    for source in sources {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let label = gtk::Label::builder()
            .label(&source)
            .tooltip_text(&source)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::Middle)
            .build();
        let remove = gtk::Button::with_label(crate::tr!("Удалить"));
        remove.add_css_class("flat");
        row.append(&label);
        row.append(&remove);
        ui.sources.append(&row);

        let weak_ui = Rc::downgrade(ui);
        let weak_state = Rc::downgrade(state);
        let source_for_remove = source.clone();
        remove.connect_clicked(move |_| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            let mut sources = state.preferences.settings.plugin_sources();
            sources.retain(|item| item != &source_for_remove);
            state.preferences.settings.set_plugin_sources(&sources);
            match state.preferences.settings.save() {
                Ok(()) => {
                    render_sources(&ui, &state);
                    ui.source_feedback.set_text(crate::tr!("Источник удалён."));
                }
                Err(error) => ui.source_feedback.set_text(&crate::trf!(
                    "Не удалось сохранить источники: {error}",
                    error = error
                )),
            }
        });
    }
}

fn refresh_catalog(ui: &Rc<PluginDialogUi>, state: &Rc<Commander>) {
    let sources = state.preferences.settings.plugin_sources();
    if sources.is_empty() {
        ui.entries.borrow_mut().clear();
        clear_box(&ui.catalog);
        ui.catalog_status
            .set_text(crate::tr!("Сначала добавьте хотя бы один HTTPS-источник."));
        ui.catalog_status.set_tooltip_text(None);
        return;
    }
    let generation = ui.generation.get().wrapping_add(1);
    ui.generation.set(generation);
    ui.refresh.set_sensitive(false);
    ui.catalog_status
        .set_text(crate::tr!("Загружаем каталоги плагинов…"));
    ui.catalog_status.set_tooltip_text(None);
    clear_box(&ui.catalog);

    let weak_ui = Rc::downgrade(ui);
    let weak_state = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let loaded = gio::spawn_blocking(move || {
            sources
                .into_iter()
                .map(|source| {
                    let result = plugins::fetch_catalog(&source);
                    (source, result)
                })
                .collect::<Vec<_>>()
        })
        .await;
        let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
            return;
        };
        if ui.generation.get() != generation {
            return;
        }
        ui.refresh.set_sensitive(true);
        let loaded = match loaded {
            Ok(loaded) => loaded,
            Err(_) => {
                ui.catalog_status
                    .set_text(crate::tr!("Фоновая загрузка каталогов прервалась."));
                return;
            }
        };

        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        let mut failures = Vec::new();
        for (source, result) in loaded {
            match result {
                Ok(plugins) => {
                    for plugin in plugins {
                        if seen.insert(plugin.id.clone()) {
                            entries.push(CatalogEntry {
                                plugin,
                                source: source.clone(),
                            });
                        }
                    }
                }
                Err(error) => failures.push((source, error)),
            }
        }
        ui.entries.replace(entries);
        render_catalog(&ui, &state);

        let count = ui.entries.borrow().len();
        let mut status = crate::trf!(
            "Загружено плагинов: {count}. Ошибок источников: {errors}.",
            count = count,
            errors = failures.len()
        );
        if !failures.is_empty() {
            status.push('\n');
            status.push_str(
                &failures
                    .iter()
                    .take(3)
                    .map(|(source, error)| format!("{source}: {error}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        ui.catalog_status.set_text(&status);
        ui.catalog_status
            .set_tooltip_text((!failures.is_empty()).then_some(status.as_str()));
    });
}

fn render_catalog(ui: &Rc<PluginDialogUi>, state: &Rc<Commander>) {
    clear_box(&ui.catalog);
    let entries = ui.entries.borrow().clone();
    if entries.is_empty() {
        let empty = gtk::Label::builder()
            .label(crate::tr!("Подходящие WDX-плагины не найдены."))
            .xalign(0.0)
            .margin_top(16)
            .build();
        empty.add_css_class("dim-label");
        ui.catalog.append(&empty);
        return;
    }
    for entry in entries {
        ui.catalog.append(&plugin_row(ui, state, entry));
    }
}

fn plugin_row(ui: &Rc<PluginDialogUi>, state: &Rc<Commander>, entry: CatalogEntry) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 6);
    row.set_margin_top(6);
    row.set_margin_bottom(6);
    row.set_margin_start(4);
    row.set_margin_end(4);

    let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let title = gtk::Label::builder()
        .label(&entry.plugin.name)
        .xalign(0.0)
        .hexpand(true)
        .wrap(true)
        .build();
    title.add_css_class("heading");
    let version = gtk::Label::new(Some(&format!(
        "WDX {} · {}",
        entry.plugin.version,
        if entry.plugin.archive.unwrap_or(false) {
            crate::tr!("архив")
        } else {
            crate::tr!("файл")
        }
    )));
    version.add_css_class("dim-label");
    title_row.append(&title);
    title_row.append(&version);
    row.append(&title_row);

    if !entry.plugin.description.trim().is_empty() {
        let description = gtk::Label::builder()
            .label(&entry.plugin.description)
            .wrap(true)
            .xalign(0.0)
            .build();
        row.append(&description);
    }

    let source = gtk::Label::builder()
        .label(crate::trf!("Источник: {}", entry.source))
        .tooltip_text(&entry.source)
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::Middle)
        .build();
    source.add_css_class("dim-label");
    row.append(&source);

    let managed_dir = managed_directory(&entry.plugin);
    let has_files = plugins::managed_plugin_path(&entry.plugin.id)
        .ok()
        .flatten()
        .is_some();
    let configured = managed_dir
        .as_deref()
        .is_some_and(|directory| configured_under(&state.preferences.settings, directory));
    let status_text = if has_files && configured {
        crate::tr!("Установлен")
    } else if has_files {
        crate::tr!("Файлы установлены, но плагин не подключён")
    } else {
        crate::tr!("Не установлен")
    };

    let action_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let status = gtk::Label::builder()
        .label(status_text)
        .xalign(0.0)
        .hexpand(true)
        .wrap(true)
        .build();
    if !has_files {
        status.add_css_class("dim-label");
    }
    let install = gtk::Button::with_label(if has_files {
        crate::tr!("Переустановить")
    } else {
        crate::tr!("Установить")
    });
    install.add_css_class("suggested-action");
    let remove = gtk::Button::with_label(crate::tr!("Удалить"));
    remove.add_css_class("destructive-action");
    remove.set_visible(has_files);
    action_row.append(&status);
    action_row.append(&install);
    action_row.append(&remove);
    row.append(&action_row);

    {
        let weak_ui = Rc::downgrade(ui);
        let weak_state = Rc::downgrade(state);
        let plugin = entry.plugin.clone();
        let status_for_install = status.clone();
        let install_for_result = install.clone();
        let remove_for_result = remove.clone();
        install.connect_clicked(move |_| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            install_for_result.set_sensitive(false);
            status_for_install.set_text(crate::tr!("Загрузка и проверка SHA-256…"));
            let plugin = plugin.clone();
            let weak_ui = Rc::downgrade(&ui);
            let weak_state = Rc::downgrade(&state);
            let status = status_for_install.clone();
            let install = install_for_result.clone();
            let remove = remove_for_result.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || plugins::install(&plugin)).await;
                let (Some(_ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                    return;
                };
                install.set_sensitive(true);
                match result {
                    Ok(Ok(path)) => {
                        let mut paths = state.preferences.settings.wdx_plugins();
                        if let Some(directory) = managed_directory_for_path(&path) {
                            paths.retain(|item| !Path::new(item).starts_with(&directory));
                        }
                        let text = path.to_string_lossy().into_owned();
                        if !paths.iter().any(|item| item == &text) {
                            paths.push(text);
                        }
                        state.preferences.settings.set_wdx_plugins(&paths);
                        match state.preferences.settings.save() {
                            Ok(()) => {
                                status.set_text(crate::tr!("Установлен"));
                                install.set_label(crate::tr!("Переустановить"));
                                remove.set_visible(true);
                                state.set_status(&crate::trf!(
                                    "Плагин установлен: {}",
                                    path.display()
                                ));
                            }
                            Err(error) => {
                                let message = crate::trf!(
                                    "Плагин установлен, но настройки не сохранены: {error}",
                                    error = error
                                );
                                status.set_text(&message);
                                status.set_tooltip_text(Some(&message));
                                state.show_error(
                                    crate::tr!("Не удалось сохранить настройки плагина"),
                                    &error.to_string(),
                                    true,
                                );
                            }
                        }
                    }
                    Ok(Err(error)) => {
                        let message =
                            crate::trf!("Не удалось установить плагин: {error}", error = error);
                        status.set_text(&message);
                        status.set_tooltip_text(Some(&message));
                    }
                    Err(_) => {
                        status.set_text(crate::tr!("Установка плагина прервалась."));
                    }
                }
            });
        });
    }

    {
        let weak_ui = Rc::downgrade(ui);
        let weak_state = Rc::downgrade(state);
        let plugin = entry.plugin;
        let status_for_remove = status.clone();
        let install_for_remove = install.clone();
        let remove_for_result = remove.clone();
        remove.connect_clicked(move |_| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            let Some(directory) = managed_directory(&plugin) else {
                status_for_remove.set_text(crate::tr!("Не удалось определить папку плагина."));
                return;
            };
            remove_for_result.set_sensitive(false);
            status_for_remove.set_text(crate::tr!("Удаление плагина…"));
            let directory_for_remove = directory.clone();
            let weak_ui = Rc::downgrade(&ui);
            let weak_state = Rc::downgrade(&state);
            let status = status_for_remove.clone();
            let install = install_for_remove.clone();
            let remove = remove_for_result.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    plugins::remove_managed_files(&directory_for_remove)
                })
                .await;
                let (Some(_ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                    return;
                };
                remove.set_sensitive(true);
                match result {
                    Ok(Ok(_)) => {
                        let mut paths = state.preferences.settings.wdx_plugins();
                        paths.retain(|item| !Path::new(item).starts_with(&directory));
                        state.preferences.settings.set_wdx_plugins(&paths);
                        match state.preferences.settings.save() {
                            Ok(()) => {
                                status.set_text(crate::tr!("Не установлен"));
                                install.set_label(crate::tr!("Установить"));
                                remove.set_visible(false);
                                state.set_status(crate::tr!("Плагин удалён."));
                            }
                            Err(error) => {
                                let message = crate::trf!(
                                    "Плагин удалён, но настройки не сохранены: {error}",
                                    error = error
                                );
                                status.set_text(&message);
                                status.set_tooltip_text(Some(&message));
                                state.show_error(
                                    crate::tr!("Не удалось сохранить настройки плагина"),
                                    &error.to_string(),
                                    true,
                                );
                            }
                        }
                    }
                    Ok(Err(error)) => {
                        let message =
                            crate::trf!("Не удалось удалить плагин: {error}", error = error);
                        status.set_text(&message);
                        status.set_tooltip_text(Some(&message));
                    }
                    Err(_) => status.set_text(crate::tr!("Удаление плагина прервалось.")),
                }
            });
        });
    }

    row
}

fn managed_directory(plugin: &Plugin) -> Option<PathBuf> {
    plugins::plugins_dir()
        .ok()
        .map(|root| root.join(&plugin.id))
}

fn managed_directory_for_path(path: &Path) -> Option<PathBuf> {
    let root = plugins::plugins_dir().ok()?;
    let relative = path.strip_prefix(&root).ok()?;
    let id = relative.components().next()?;
    Some(root.join(id.as_os_str()))
}

fn configured_under(settings: &crate::settings::Settings, directory: &Path) -> bool {
    settings
        .wdx_plugins()
        .iter()
        .any(|path| Path::new(path).starts_with(directory))
}

fn clear_box(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}
