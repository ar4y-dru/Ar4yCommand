use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
};

use gtk::{gio, glib, pango, prelude::*};

use super::{Commander, clear_box, path_label};
use crate::plugins::{self, InstalledPlugin, Plugin, PluginSource, PluginType, UpdateStatus};

#[derive(Clone)]
struct CatalogEntry {
    plugin: Plugin,
    source: String,
}

struct PluginDialogUi {
    sources: gtk::Box,
    source_entry: gtk::Entry,
    source_feedback: gtk::Label,
    allowlist: gtk::Entry,
    trusted_keys: gtk::Entry,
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
        .default_width(900)
        .default_height(740)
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
            "Плагины WDX, WCX, WLX и WFX выполняются с правами пользователя и не изолированы. Устанавливайте только доверенные пакеты из проверенных источников. Каждый пакет проверяется по SHA-256, но контрольная сумма подтверждает целостность, а не безопасность."
        ))
        .wrap(true)
        .xalign(0.0)
        .build();
    warning.add_css_class("dim-label");
    content.append(&warning);

    let signature_warning = gtk::Label::builder()
        .label(crate::tr!(
            "Закреплённые ключи Ed25519 разрешают установку только пакетов с действительной подписью. Пустой список сохраняет установку неподписанных пакетов."
        ))
        .wrap(true)
        .xalign(0.0)
        .build();
    signature_warning.add_css_class("dim-label");
    content.append(&signature_warning);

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

    let security_label = gtk::Label::builder()
        .label(crate::tr!("Разрешённые SHA-256 (через пробел или запятую)"))
        .xalign(0.0)
        .build();
    security_label.add_css_class("heading");
    content.append(&security_label);
    let security_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let allowlist = gtk::Entry::builder()
        .placeholder_text(crate::tr!(
            "Пусто — разрешить любые пакеты с корректной SHA-256"
        ))
        .hexpand(true)
        .build();
    allowlist.set_text(
        &state
            .preferences
            .settings
            .plugin_sha256_allowlist()
            .join(" "),
    );
    let save_allowlist = gtk::Button::with_label(crate::tr!("Сохранить список"));
    security_row.append(&allowlist);
    security_row.append(&save_allowlist);
    content.append(&security_row);

    let trusted_label = gtk::Label::builder()
        .label(crate::tr!("Доверенные публичные ключи Ed25519"))
        .xalign(0.0)
        .build();
    trusted_label.add_css_class("heading");
    content.append(&trusted_label);
    let trusted_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let trusted_keys = gtk::Entry::builder()
        .placeholder_text(crate::tr!(
            "64 hex-символа на ключ; несколько значений через пробел или запятую"
        ))
        .hexpand(true)
        .build();
    trusted_keys.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Доверенные публичные ключи Ed25519"
    ))]);
    trusted_keys.set_text(
        &state
            .preferences
            .settings
            .plugin_trusted_public_keys()
            .join(" "),
    );
    let save_trusted = gtk::Button::with_label(crate::tr!("Сохранить ключи"));
    trusted_row.append(&trusted_keys);
    trusted_row.append(&save_trusted);
    content.append(&trusted_row);

    let catalog_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let catalog_heading = gtk::Label::builder()
        .label(crate::tr!("Доступные плагины WDX, WCX, WLX и WFX"))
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
        .min_content_height(280)
        .child(&catalog)
        .build();
    content.append(&scroller);

    let ui = Rc::new(PluginDialogUi {
        sources,
        source_entry: source_entry.clone(),
        source_feedback: source_feedback.clone(),
        allowlist: allowlist.clone(),
        trusted_keys: trusted_keys.clone(),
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
            let mut sources = state.preferences.settings.plugin_source_entries();
            if sources.iter().any(|source| source.url == value) {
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
            sources.push(PluginSource::new(value, true));
            state
                .preferences
                .settings
                .set_plugin_source_entries(&sources);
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
        save_allowlist.connect_clicked(move |_| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            let values = ui
                .allowlist
                .text()
                .split(|character: char| character.is_whitespace() || character == ',')
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if values.iter().any(|value| {
                value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) {
                ui.source_feedback.set_text(crate::tr!(
                    "Некоторые SHA-256 имеют неверный формат. Нужно 64 шестнадцатеричных символа."
                ));
                return;
            }
            ui.allowlist.set_text(&values.join(" "));
            state
                .preferences
                .settings
                .set_plugin_sha256_allowlist(&values);
            match state.preferences.settings.save() {
                Ok(()) => ui.source_feedback.set_text(&crate::trf!(
                    "Список разрешённых SHA-256 сохранён: {count}.",
                    count = values.len()
                )),
                Err(error) => ui.source_feedback.set_text(&crate::trf!(
                    "Не удалось сохранить список SHA-256: {error}",
                    error = error
                )),
            }
        });
    }

    {
        let weak_ui = Rc::downgrade(&ui);
        let weak_state = Rc::downgrade(state);
        save_trusted.connect_clicked(move |_| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            let values = match plugins::parse_trusted_public_keys(&ui.trusted_keys.text()) {
                Ok(values) => values,
                Err(error) => {
                    ui.source_feedback.set_text(&error);
                    return;
                }
            };
            ui.trusted_keys.set_text(&values.join(" "));
            state
                .preferences
                .settings
                .set_plugin_trusted_public_keys(&values);
            match state.preferences.settings.save() {
                Ok(()) => ui.source_feedback.set_text(&crate::trf!(
                    "Доверенных ключей Ed25519 сохранено: {count}.",
                    count = values.len()
                )),
                Err(error) => ui.source_feedback.set_text(&crate::trf!(
                    "Не удалось сохранить доверенные ключи Ed25519: {error}",
                    error = error
                )),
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
    let sources = state.preferences.settings.plugin_source_entries();
    if sources.is_empty() {
        let empty = gtk::Label::builder()
            .label(crate::tr!("Источники пока не добавлены."))
            .xalign(0.0)
            .build();
        empty.add_css_class("dim-label");
        ui.sources.append(&empty);
        return;
    }
    for (index, source) in sources.into_iter().enumerate() {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let enabled = gtk::CheckButton::new();
        enabled.set_active(source.enabled);
        enabled.set_tooltip_text(Some(crate::tr!("Включить источник")));
        let entry = gtk::Entry::builder()
            .text(&source.url)
            .tooltip_text(&source.url)
            .hexpand(true)
            .build();
        let save = gtk::Button::with_label(crate::tr!("Сохранить"));
        save.add_css_class("flat");
        let remove = gtk::Button::with_label(crate::tr!("Удалить"));
        remove.add_css_class("flat");
        row.append(&enabled);
        row.append(&entry);
        row.append(&save);
        row.append(&remove);
        ui.sources.append(&row);

        {
            let weak_ui = Rc::downgrade(ui);
            let weak_state = Rc::downgrade(state);
            enabled.connect_toggled(move |button| {
                let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                    return;
                };
                let mut sources = state.preferences.settings.plugin_source_entries();
                let Some(current) = sources.get_mut(index) else {
                    return;
                };
                if current.enabled == button.is_active() {
                    return;
                }
                current.enabled = button.is_active();
                state
                    .preferences
                    .settings
                    .set_plugin_source_entries(&sources);
                if let Err(error) = state.preferences.settings.save() {
                    ui.source_feedback.set_text(&crate::trf!(
                        "Не удалось сохранить источники: {error}",
                        error = error
                    ));
                }
            });
        }
        {
            let weak_ui = Rc::downgrade(ui);
            let weak_state = Rc::downgrade(state);
            let entry_for_save = entry.clone();
            save.connect_clicked(move |_| {
                let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                    return;
                };
                let value = entry_for_save.text().trim().to_owned();
                if let Err(error) = plugins::valid_source_url(&value) {
                    ui.source_feedback.set_text(&error);
                    return;
                }
                let mut sources = state.preferences.settings.plugin_source_entries();
                if sources
                    .iter()
                    .enumerate()
                    .any(|(other, item)| other != index && item.url == value)
                {
                    ui.source_feedback
                        .set_text(crate::tr!("Этот источник уже добавлен."));
                    return;
                }
                let Some(current) = sources.get_mut(index) else {
                    return;
                };
                current.url = value;
                state
                    .preferences
                    .settings
                    .set_plugin_source_entries(&sources);
                match state.preferences.settings.save() {
                    Ok(()) => {
                        render_sources(&ui, &state);
                        ui.source_feedback
                            .set_text(crate::tr!("Источник сохранён."));
                    }
                    Err(error) => ui.source_feedback.set_text(&crate::trf!(
                        "Не удалось сохранить источники: {error}",
                        error = error
                    )),
                }
            });
        }
        {
            let weak_ui = Rc::downgrade(ui);
            let weak_state = Rc::downgrade(state);
            remove.connect_clicked(move |_| {
                let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                    return;
                };
                let mut sources = state.preferences.settings.plugin_source_entries();
                if index >= sources.len() {
                    return;
                }
                sources.remove(index);
                state
                    .preferences
                    .settings
                    .set_plugin_source_entries(&sources);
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
}

fn refresh_catalog(ui: &Rc<PluginDialogUi>, state: &Rc<Commander>) {
    let sources = plugins::enabled_source_urls(&state.preferences.settings.plugin_source_entries());
    if sources.is_empty() {
        ui.entries.borrow_mut().clear();
        clear_box(&ui.catalog);
        ui.catalog_status.set_text(crate::tr!(
            "Нет включённых источников. Включите источник или добавьте новый."
        ));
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
            .label(crate::tr!(
                "Подходящие плагины WDX, WCX, WLX и WFX не найдены."
            ))
            .xalign(0.0)
            .margin_top(16)
            .build();
        empty.add_css_class("dim-label");
        ui.catalog.append(&empty);
        return;
    }
    let installed = plugins::installed_plugins().unwrap_or_default();
    let by_id = installed
        .iter()
        .map(|plugin| (plugin.id.as_str(), plugin))
        .collect::<HashMap<_, _>>();
    for entry in entries {
        ui.catalog
            .append(&plugin_row(ui, state, entry, &installed, &by_id));
    }
}

fn plugin_row(
    ui: &Rc<PluginDialogUi>,
    state: &Rc<Commander>,
    entry: CatalogEntry,
    installed: &[InstalledPlugin],
    by_id: &HashMap<&str, &InstalledPlugin>,
) -> gtk::Box {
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
    let plugin_type = entry.plugin.kind().map_or_else(
        || entry.plugin.plugin_type.to_ascii_uppercase(),
        |kind| kind.as_str().to_ascii_uppercase(),
    );
    let version = gtk::Label::new(Some(&format!(
        "{} {} · {}",
        plugin_type,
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

    let dependency_text = if entry.plugin.dependencies.is_empty() {
        String::new()
    } else {
        crate::trf!("Зависимости: {}", entry.plugin.dependencies.join(", "))
    };
    if !dependency_text.is_empty() {
        let dependencies = gtk::Label::builder()
            .label(&dependency_text)
            .wrap(true)
            .xalign(0.0)
            .build();
        dependencies.add_css_class("dim-label");
        row.append(&dependencies);
    }

    let signature_text = match (&entry.plugin.signature, &entry.plugin.signing_key) {
        (Some(_), Some(key)) => {
            let trusted = plugins::normalize_ed25519_public_key(key).is_some_and(|key| {
                state
                    .preferences
                    .settings
                    .plugin_trusted_public_keys()
                    .contains(&key)
            });
            if trusted {
                crate::tr!("Подпись Ed25519: ключ закреплён")
            } else {
                crate::tr!("Подпись Ed25519: ключ не закреплён")
            }
        }
        _ => crate::tr!("Без подписи Ed25519"),
    };
    let signature = gtk::Label::builder()
        .label(signature_text)
        .xalign(0.0)
        .wrap(true)
        .build();
    signature.add_css_class("dim-label");
    row.append(&signature);

    let managed_dir = managed_directory(&entry.plugin);
    let has_files = plugins::managed_plugin_path(&entry.plugin.id)
        .ok()
        .flatten()
        .is_some();
    let installed_plugin = by_id.get(entry.plugin.id.as_str()).copied();
    let configured = managed_dir.as_deref().is_some_and(|directory| {
        configured_under(&state.preferences.settings, directory, entry.plugin.kind())
    });
    let update = plugins::update_status(installed_plugin, &entry.plugin);
    let status_text = match update {
        UpdateStatus::Available => crate::trf!(
            "Доступно обновление: {}",
            installed_plugin.map_or("", |plugin| plugin.version.as_str())
        ),
        UpdateStatus::NotInstalled if has_files => {
            crate::tr!("Файлы установлены, но плагин не подключён").into()
        }
        UpdateStatus::NotInstalled => crate::tr!("Не установлен").into(),
        _ if installed_plugin.is_some_and(|plugin| !plugin.enabled) => {
            crate::tr!("Отключён").into()
        }
        _ if has_files && configured => crate::tr!("Установлен").into(),
        UpdateStatus::Unmanaged if has_files => {
            crate::tr!("Файлы установлены, но плагин не подключён").into()
        }
        _ => crate::tr!("Не установлен").into(),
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
    let install_label = match update {
        UpdateStatus::Available => crate::tr!("Обновить"),
        _ if has_files => crate::tr!("Переустановить"),
        _ => crate::tr!("Установить"),
    };
    let install = gtk::Button::with_label(install_label);
    install.add_css_class("suggested-action");
    action_row.append(&status);
    if let Some(plugin) = installed_plugin.filter(|p| p.plugin_type == PluginType::Wfx && p.enabled)
    {
        let open = gtk::Button::with_label(crate::tr!("Открыть в панели"));
        let id = plugin.id.clone();
        let weak = Rc::downgrade(state);
        open.connect_clicked(move |button| {
            if let Some(state) = weak.upgrade() {
                if let Some(window) = button.root().and_downcast::<gtk::Window>() {
                    window.close();
                }
                super::wfx_panel::enter(&state, state.active.get(), &id);
            }
        });
        action_row.append(&open);
    }
    action_row.append(&install);

    let toggle =
        gtk::Button::with_label(if installed_plugin.is_some_and(|plugin| plugin.enabled) {
            crate::tr!("Отключить")
        } else {
            crate::tr!("Включить")
        });
    toggle.set_visible(installed_plugin.is_some());
    action_row.append(&toggle);

    let rollback = gtk::Button::with_label(crate::tr!("Откатить"));
    rollback.set_visible(
        installed_plugin.is_some_and(|plugin| plugin.previous.is_some() && plugin.enabled),
    );
    action_row.append(&rollback);

    let remove = gtk::Button::with_label(crate::tr!("Удалить"));
    remove.add_css_class("destructive-action");
    remove.set_visible(installed_plugin.is_some() || has_files);
    action_row.append(&remove);
    row.append(&action_row);

    {
        let weak_ui = Rc::downgrade(ui);
        let weak_state = Rc::downgrade(state);
        let plugin = entry.plugin.clone();
        let source = entry.source.clone();
        let catalog = ui
            .entries
            .borrow()
            .iter()
            .map(|entry| entry.plugin.clone())
            .collect::<Vec<_>>();
        let sources = ui
            .entries
            .borrow()
            .iter()
            .map(|entry| (entry.plugin.id.clone(), entry.source.clone()))
            .collect::<HashMap<_, _>>();
        let installed_snapshot = installed.to_vec();
        install.connect_clicked(move |button| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            button.set_sensitive(false);
            ui.catalog_status
                .set_text(crate::tr!("Загрузка зависимостей и плагина…"));
            let plugin = plugin.clone();
            let source = source.clone();
            let catalog = catalog.clone();
            let sources = sources.clone();
            let installed_snapshot = installed_snapshot.clone();
            let allowlist = state.preferences.settings.plugin_sha256_allowlist();
            let trusted_keys = state.preferences.settings.plugin_trusted_public_keys();
            let wfx = state.wfx.clone();
            let weak_ui = Rc::downgrade(&ui);
            let weak_state = Rc::downgrade(&state);
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    let plan = plugins::install_plan(&plugin, &catalog, &installed_snapshot)?;
                    for item in &plan {
                        let item_source = if item.id == plugin.id {
                            source.as_str()
                        } else {
                            sources.get(&item.id).map_or("", String::as_str)
                        };
                        plugins::install_from_source(item, item_source, &allowlist, &trusted_keys)?;
                        wfx.forget(&item.id);
                    }
                    Ok::<_, String>(plan.len())
                })
                .await;
                let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                    return;
                };
                let root = plugins::plugins_dir().ok();
                match result {
                    Ok(Ok(count)) => {
                        if let Some(root) = &root {
                            plugins::sync_managed_wdx(&state.preferences.settings, root);
                            if let Err(error) = state.preferences.settings.save() {
                                ui.catalog_status.set_text(&crate::trf!(
                                    "Плагины установлены, но настройки не сохранены: {error}",
                                    error = error
                                ));
                                render_catalog(&ui, &state);
                                return;
                            }
                        }
                        ui.catalog_status.set_text(&crate::trf!(
                            "Установка завершена. Плагинов: {count}.",
                            count = count
                        ));
                        render_catalog(&ui, &state);
                    }
                    Ok(Err(error)) => ui.catalog_status.set_text(&crate::trf!(
                        "Не удалось установить плагин: {error}",
                        error = error
                    )),
                    Err(_) => ui
                        .catalog_status
                        .set_text(crate::tr!("Установка плагина прервалась.")),
                }
            });
        });
    }

    {
        let weak_ui = Rc::downgrade(ui);
        let weak_state = Rc::downgrade(state);
        let id = entry.plugin.id.clone();
        let enable = !installed_plugin.is_some_and(|plugin| plugin.enabled);
        toggle.connect_clicked(move |button| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            button.set_sensitive(false);
            let id = id.clone();
            let wfx = state.wfx.clone();
            let weak_ui = Rc::downgrade(&ui);
            let weak_state = Rc::downgrade(&state);
            glib::spawn_future_local(async move {
                let id_for_worker = id.clone();
                let result = gio::spawn_blocking(move || {
                    let root = plugins::plugins_dir()?;
                    plugins::set_enabled(&root, &id_for_worker, enable)?;
                    if !enable {
                        wfx.forget(&id_for_worker);
                    }
                    Ok::<_, String>(root)
                })
                .await;
                let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                    return;
                };
                match result {
                    Ok(Ok(root)) => {
                        plugins::sync_managed_wdx(&state.preferences.settings, &root);
                        if let Err(error) = state.preferences.settings.save() {
                            ui.catalog_status.set_text(&crate::trf!(
                                "Плагин переключён, но настройки не сохранены: {error}",
                                error = error
                            ));
                        } else {
                            ui.catalog_status.set_text(if enable {
                                crate::tr!("Плагин включён.")
                            } else {
                                crate::tr!("Плагин отключён.")
                            });
                        }
                        render_catalog(&ui, &state);
                    }
                    Ok(Err(error)) => ui.catalog_status.set_text(&crate::trf!(
                        "Не удалось переключить плагин: {error}",
                        error = error
                    )),
                    Err(_) => ui
                        .catalog_status
                        .set_text(crate::tr!("Переключение плагина прервалось.")),
                }
            });
        });
    }

    {
        let weak_ui = Rc::downgrade(ui);
        let weak_state = Rc::downgrade(state);
        let id = entry.plugin.id.clone();
        rollback.connect_clicked(move |button| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            button.set_sensitive(false);
            let id = id.clone();
            let wfx = state.wfx.clone();
            let weak_ui = Rc::downgrade(&ui);
            let weak_state = Rc::downgrade(&state);
            glib::spawn_future_local(async move {
                let id_for_worker = id.clone();
                let result = gio::spawn_blocking(move || {
                    let root = plugins::plugins_dir()?;
                    let path = plugins::rollback(&root, &id_for_worker)?;
                    wfx.forget(&id_for_worker);
                    Ok::<_, String>((root, path))
                })
                .await;
                let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                    return;
                };
                match result {
                    Ok(Ok((root, path))) => {
                        plugins::sync_managed_wdx(&state.preferences.settings, &root);
                        if let Err(error) = state.preferences.settings.save() {
                            ui.catalog_status.set_text(&crate::trf!(
                                "Откат выполнен, но настройки не сохранены: {error}",
                                error = error
                            ));
                        } else {
                            ui.catalog_status
                                .set_text(&crate::trf!("Откат выполнен: {}", path_label(&path)));
                        }
                        render_catalog(&ui, &state);
                    }
                    Ok(Err(error)) => ui.catalog_status.set_text(&crate::trf!(
                        "Не удалось откатить плагин: {error}",
                        error = error
                    )),
                    Err(_) => ui
                        .catalog_status
                        .set_text(crate::tr!("Откат плагина прервался.")),
                }
            });
        });
    }

    {
        let weak_ui = Rc::downgrade(ui);
        let weak_state = Rc::downgrade(state);
        let id = entry.plugin.id;
        remove.connect_clicked(move |button| {
            let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                return;
            };
            button.set_sensitive(false);
            let id = id.clone();
            let wfx = state.wfx.clone();
            let weak_ui = Rc::downgrade(&ui);
            let weak_state = Rc::downgrade(&state);
            glib::spawn_future_local(async move {
                let id_for_worker = id.clone();
                let result = gio::spawn_blocking(move || {
                    let root = plugins::plugins_dir()?;
                    plugins::remove_installed(&root, &id_for_worker)?;
                    wfx.forget(&id_for_worker);
                    Ok::<_, String>(root)
                })
                .await;
                let (Some(ui), Some(state)) = (weak_ui.upgrade(), weak_state.upgrade()) else {
                    return;
                };
                match result {
                    Ok(Ok(root)) => {
                        plugins::sync_managed_wdx(&state.preferences.settings, &root);
                        if let Err(error) = state.preferences.settings.save() {
                            ui.catalog_status.set_text(&crate::trf!(
                                "Плагин удалён, но настройки не сохранены: {error}",
                                error = error
                            ));
                        } else {
                            ui.catalog_status.set_text(crate::tr!("Плагин удалён."));
                        }
                        render_catalog(&ui, &state);
                    }
                    Ok(Err(error)) => ui.catalog_status.set_text(&crate::trf!(
                        "Не удалось удалить плагин: {error}",
                        error = error
                    )),
                    Err(_) => ui
                        .catalog_status
                        .set_text(crate::tr!("Удаление плагина прервалось.")),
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

fn configured_under(
    settings: &crate::settings::Settings,
    directory: &Path,
    plugin_type: Option<PluginType>,
) -> bool {
    let configured_in_settings = plugin_type == Some(PluginType::Wdx)
        && settings
            .wdx_plugins()
            .iter()
            .any(|path| Path::new(path).starts_with(directory));
    configured_in_settings
        || plugin_type.is_some_and(|plugin_type| {
            plugins::enabled_plugin_paths(plugin_type)
                .iter()
                .any(|path| path.starts_with(directory))
        })
}
