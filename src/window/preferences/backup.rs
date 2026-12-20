use std::{
    cell::Cell,
    io,
    path::PathBuf,
    rc::{Rc, Weak},
};

use gtk::{gio, glib, prelude::*};
use zeroize::Zeroizing;

use super::{Commander, apply, workspaces};
use crate::{
    files,
    settings::{
        EncryptedBackup, OptionId, SettingsBackup,
        network_keepass::{self, DatabaseAccess},
        restore_passwords,
    },
    window::shortcuts,
};

const EXPORT: &str = "Экспорт настроек";
const IMPORT: &str = "Импорт настроек";

pub(super) fn add_menu(state: &Rc<Commander>, window: &gtk::ApplicationWindow, menu: &gio::Menu) {
    let section = gio::Menu::new();
    let busy = Rc::new(Cell::new(false));
    for (id, label, saving) in [
        ("export-settings", crate::tr!(EXPORT), true),
        ("import-settings", crate::tr!(IMPORT), false),
    ] {
        let action = gio::SimpleAction::new(id, None);
        let weak = Rc::downgrade(state);
        let busy = Rc::clone(&busy);
        action.connect_activate(move |_, _| {
            let Some(window) = weak.upgrade().and_then(|state| state.window.upgrade()) else {
                return;
            };
            if busy.replace(true) {
                return;
            }
            let (weak, busy) = (weak.clone(), Rc::clone(&busy));
            glib::spawn_future_local(async move {
                if saving {
                    export(&window, &weak).await;
                } else {
                    import(&window, &weak).await;
                }
                busy.set(false);
            });
        });
        window.add_action(&action);
        section.append(Some(&format!("{label}…")), Some(&format!("win.{id}")));
    }
    menu.append_section(None, &section);
}

async fn export(window: &gtk::ApplicationWindow, weak: &Weak<Commander>) {
    let prompt = prompt(
        window,
        crate::tr!(EXPORT),
        crate::tr!("Сохранить копию настроек"),
        crate::tr!(
            "Копия сохранит оформление, раскладку окна, поведение, сочетания клавиш, избранное, рабочие наборы, закреплённые команды и шаблоны поиска. История не сохраняется."
        ),
    );
    let options = options_box(&prompt);
    let network = choice(&options, crate::tr!("Включить сетевые адреса"), None);
    let passwords = choice(
        &options,
        crate::tr!("Включить пароли избранных подключений"),
        Some(&network),
    );
    let vault_path = weak.upgrade().and_then(|state| {
        let config = &state.preferences.settings;
        config
            .keepass_database()
            .filter(|_| config.keepass_enabled())
    });
    let vault = choice(
        &options,
        crate::tr!("Включить всю базу KeePass, включая записи других приложений"),
        Some(&network),
    );
    vault.set_visible(vault_path.is_some());
    if vault_path.is_some() {
        passwords.set_label(Some(crate::tr!("Включить пароли из Secret Service")));
        let other = passwords.clone();
        vault.connect_toggled(move |vault| {
            if vault.is_active() {
                other.set_active(false);
            }
        });
        let other = vault.clone();
        passwords.connect_toggled(move |button| {
            if button.is_active() {
                other.set_active(false);
            }
        });
    }
    passwords.set_tooltip_text(Some(crate::tr!(
        "Копия будет зашифрована отдельным паролем."
    )));
    prompt
        .add_button(crate::tr!("Выбрать файл…"), gtk::ResponseType::Accept)
        .add_css_class("suggested-action");
    prompt.set_default_response(gtk::ResponseType::Accept);
    let response = prompt.run_future().await;
    prompt.close();
    if response != gtk::ResponseType::Accept {
        return;
    }
    let include_network = network.is_active();
    let include_passwords = passwords.is_active() || vault.is_active();
    let path = match choose_file(window, gtk::FileChooserAction::Save, include_passwords).await {
        Ok(Some(path)) => path,
        Ok(None) => return,
        Err(error) => {
            return failure(
                window,
                crate::tr!(EXPORT),
                crate::tr!("Не удалось сохранить копию"),
                &error,
            );
        }
    };
    let Some(state) = weak.upgrade() else { return };
    let preferences = &state.preferences;
    let layout = preferences.window_layout(window, &state.panes);
    let data = match preferences.settings.export_backup(layout, include_network) {
        Ok(data) => data,
        Err(error) => {
            return failure(
                window,
                crate::tr!(EXPORT),
                crate::tr!("Не удалось сохранить копию"),
                &error,
            );
        }
    };
    if vault.is_active() {
        let Some(source) = vault_path else {
            return;
        };
        let keyfile = preferences.settings.keepass_keyfile();
        let access = match state
            .network_credentials
            .ensure_access(window, &source, keyfile.as_deref())
            .await
        {
            Ok(Some(access)) => access,
            Ok(None) => return,
            Err(e) => {
                return failure(
                    window,
                    crate::tr!(EXPORT),
                    crate::tr!("Не удалось открыть базу"),
                    &e,
                );
            }
        };
        let Some(passphrase) = ask_passphrase(window, true).await else {
            return;
        };
        let result = gio::spawn_blocking(move || {
            let bytes = EncryptedBackup::seal_vault(&data, &source, &access, &passphrase)?;
            SettingsBackup::write(&path, &bytes)
        })
        .await
        .unwrap_or_else(|_| Err(io::Error::other(crate::tr!("Сбой экспорта."))));
        match result {
            Ok(()) => message(
                window,
                crate::tr!(EXPORT),
                crate::tr!("Зашифрованная копия сохранена"),
                crate::tr!(
                    "Настройки, сетевые адреса, база KeePass и выбранный keyfile защищены отдельным паролем резервной копии."
                ),
                gtk::MessageType::Info,
            ),
            Err(error) => failure(
                window,
                crate::tr!(EXPORT),
                crate::tr!("Не удалось сохранить копию"),
                &error,
            ),
        }
        return;
    }
    drop(state);
    let label = files::display(path.as_os_str());
    let mut count = 0;
    let encryption = if include_passwords {
        let scope = match SettingsBackup::from_bytes(data.as_bytes()) {
            Ok(backup) => backup.password_scope(),
            Err(error) => {
                return failure(
                    window,
                    crate::tr!(EXPORT),
                    crate::tr!("Не удалось сохранить копию"),
                    &error,
                );
            }
        };
        let Some(passphrase) = ask_passphrase(window, true).await else {
            return;
        };
        let records = match scope.load().await {
            Ok(records) if !records.is_empty() => records,
            Ok(_) => {
                return message(
                    window,
                    crate::tr!(EXPORT),
                    crate::tr!("Сохранённые пароли не найдены"),
                    crate::tr!(
                        "Для избранных серверов нет постоянно сохранённых паролей. Можно создать копию без паролей."
                    ),
                    gtk::MessageType::Warning,
                );
            }
            Err(error) => {
                return failure(
                    window,
                    crate::tr!(EXPORT),
                    crate::tr!("Не удалось сохранить копию"),
                    &error,
                );
            }
        };
        count = records.len();
        Some((passphrase, records))
    } else {
        None
    };
    if weak.upgrade().is_none() {
        return;
    }
    let result = gio::spawn_blocking(move || {
        if let Some((passphrase, records)) = encryption {
            let encrypted = EncryptedBackup::seal(&data, &records, &passphrase)?;
            SettingsBackup::write(&path, &encrypted)
        } else {
            SettingsBackup::write(&path, data.as_bytes())
        }
    })
    .await
    .unwrap_or_else(|_| Err(io::Error::other(crate::tr!("Не удалось записать файл."))));
    if weak.upgrade().is_none() {
        return;
    }
    match result {
        Ok(()) => message(
            window,
            crate::tr!(EXPORT),
            if include_passwords {
                crate::tr!("Зашифрованная копия сохранена")
            } else {
                crate::tr!("Копия настроек сохранена")
            },
            &if include_passwords {
                crate::trf!(
                    "Паролей в копии: {count}.\n{label}",
                    count = count,
                    label = label
                )
            } else {
                label
            },
            gtk::MessageType::Info,
        ),
        Err(error) => failure(
            window,
            crate::tr!(EXPORT),
            crate::tr!("Не удалось сохранить копию"),
            &error,
        ),
    }
}

async fn import(window: &gtk::ApplicationWindow, weak: &Weak<Commander>) {
    let path = match choose_file(window, gtk::FileChooserAction::Open, false).await {
        Ok(Some(path)) => path,
        Ok(None) => return,
        Err(error) => {
            return failure(
                window,
                crate::tr!(IMPORT),
                crate::tr!("Не удалось прочитать копию"),
                &error,
            );
        }
    };
    let result = gio::spawn_blocking(move || SettingsBackup::read_bytes(&path))
        .await
        .unwrap_or_else(|_| Err(io::Error::other(crate::tr!("Не удалось открыть файл."))));
    if weak.upgrade().is_none() {
        return;
    }
    let data = match result {
        Ok(data) => data,
        Err(error) => {
            return failure(
                window,
                crate::tr!(IMPORT),
                crate::tr!("Не удалось прочитать копию"),
                &error,
            );
        }
    };
    let mut vault = None;
    let (backup, passwords) = if EncryptedBackup::has_vault(&data) {
        let Some(passphrase) = ask_passphrase(window, false).await else {
            return;
        };
        let result = gio::spawn_blocking(move || EncryptedBackup::open_vault(&data, &passphrase))
            .await
            .unwrap_or_else(|_| Err(io::Error::other(crate::tr!("Сбой чтения копии."))));
        if weak.upgrade().is_none() {
            return;
        }
        let opened = match result {
            Ok(opened) => opened,
            Err(error) => {
                return failure(
                    window,
                    crate::tr!(IMPORT),
                    crate::tr!("Не удалось открыть копию KeePass"),
                    &error,
                );
            }
        };
        let (profile, master, keyfile, bytes) = opened.into_parts();
        match SettingsBackup::from_bytes(profile.as_bytes()) {
            Ok(backup) => {
                vault = Some((master, keyfile, bytes));
                (backup, Vec::new())
            }
            Err(error) => {
                return failure(
                    window,
                    crate::tr!(IMPORT),
                    crate::tr!("Не удалось прочитать настройки копии"),
                    &error,
                );
            }
        }
    } else if EncryptedBackup::is_encrypted(&data) {
        let Some(passphrase) = ask_passphrase(window, false).await else {
            return;
        };
        let result = gio::spawn_blocking(move || EncryptedBackup::open(&data, &passphrase))
            .await
            .unwrap_or_else(|_| Err(io::Error::other(crate::tr!("Не удалось открыть копию."))));
        if weak.upgrade().is_none() {
            return;
        }
        let result = result.and_then(|(settings, passwords)| {
            let backup = SettingsBackup::from_bytes(settings.as_bytes())?;
            if !backup.password_scope().validates(&passwords) {
                return Err(io::Error::other(crate::tr!(
                    "В копии есть недопустимые записи паролей."
                )));
            }
            Ok((backup, passwords))
        });
        match result {
            Ok(value) => value,
            Err(error) => {
                return failure(
                    window,
                    crate::tr!(IMPORT),
                    crate::tr!("Не удалось прочитать копию"),
                    &error,
                );
            }
        }
    } else {
        match SettingsBackup::from_bytes(&data) {
            Ok(backup) => (backup, Vec::new()),
            Err(error) => {
                return failure(
                    window,
                    crate::tr!(IMPORT),
                    crate::tr!("Не удалось прочитать копию"),
                    &error,
                );
            }
        }
    };
    let prompt = prompt(
        window,
        crate::tr!(IMPORT),
        crate::tr!("Восстановить настройки из копии?"),
        crate::tr!(
            "Копия заменит оформление, раскладку окна, поведение, сочетания клавиш, избранное, рабочие наборы, закреплённые команды и шаблоны поиска. Текущие вкладки, история и очередь не изменятся."
        ),
    );
    let (network, restore) = if backup.includes_network() {
        let options = options_box(&prompt);
        let network = choice(
            &options,
            if vault.is_some() {
                crate::tr!("Восстановить сетевые адреса и базу KeePass в новый файл")
            } else {
                crate::tr!("Восстановить сетевые адреса")
            },
            None,
        );
        network.set_active(vault.is_some());
        let restore = (!passwords.is_empty()).then(|| {
            choice(
                &options,
                &crate::trf!("Восстановить пароли ({})", passwords.len()),
                Some(&network),
            )
        });
        if let Some(choice) = &restore {
            choice.set_tooltip_text(Some(crate::tr!(
                "Пароли, уже сохранённые на этом компьютере, не заменяются."
            )));
        }
        (Some(network), restore)
    } else {
        (None, None)
    };
    prompt
        .add_button(crate::tr!("Импортировать"), gtk::ResponseType::Accept)
        .add_css_class("destructive-action");
    prompt.set_default_response(gtk::ResponseType::Cancel);
    let response = prompt.run_future().await;
    prompt.close();
    let Some(state) = weak
        .upgrade()
        .filter(|_| response == gtk::ResponseType::Accept)
    else {
        return;
    };
    let preferences = &state.preferences;
    let settings = &preferences.settings;
    let include_network = network.is_some_and(|choice| choice.is_active());
    let mut restored = None;
    if let Some((master, keyfile, bytes)) = vault.filter(|_| include_network) {
        let result = gio::spawn_blocking(move || {
            let keyfile = keyfile.as_ref().map(|bytes| bytes.as_slice());
            network_keepass::restore_vault_with_keyfile(
                &network_keepass::default_path(),
                &bytes,
                keyfile,
            )
        })
        .await
        .unwrap_or_else(|_| Err(io::Error::other(crate::tr!("Сбой записи базы."))));
        let (path, restored_keyfile) = match result {
            Ok(paths) => paths,
            Err(error) => {
                return failure(
                    window,
                    crate::tr!(IMPORT),
                    crate::tr!("Не удалось восстановить базу"),
                    &error,
                );
            }
        };
        if let Err(error) = backup.attach_vault(&path, restored_keyfile.as_deref()) {
            return failure(
                window,
                crate::tr!(IMPORT),
                crate::tr!("Не удалось подключить базу"),
                &error,
            );
        }
        let access = match DatabaseAccess::new(master, restored_keyfile) {
            Ok(access) => access,
            Err(error) => {
                return failure(
                    window,
                    crate::tr!(IMPORT),
                    crate::tr!("Не удалось открыть базу"),
                    &error,
                );
            }
        };
        restored = Some((path, access));
    }
    let unique = settings.get(OptionId::Unique);
    if let Err(error) = settings.import_backup(&backup, include_network) {
        return failure(
            window,
            crate::tr!(IMPORT),
            crate::tr!("Не удалось восстановить настройки"),
            &error,
        );
    }
    if include_network {
        state.network_credentials.forget_master();
    }
    if let Some((path, access)) = &restored {
        state.network_credentials.remember(path, access);
    }
    workspaces::reload_saved(&state);
    shortcuts::refresh(&state);
    apply(&state);
    preferences.apply_window_layout(window, &state.panes);
    state.set_status(crate::tr!("Настройки восстановлены."));
    let mut detail = if settings.get(OptionId::Unique) == unique {
        crate::tr!("Настройки уже применены. Перезапуск не нужен.")
    } else {
        crate::tr!("Настройки применены. Режим одного экземпляра изменится при следующем запуске.")
    }
    .to_owned();
    if let Some((path, access)) = &restored {
        detail.push_str(&crate::trf!(
            "\nБаза KeePass подключена: {}",
            path.display()
        ));
        if let Some(keyfile) = access.keyfile() {
            detail.push_str(&format!("\nKeyfile: {}", keyfile.display()));
        }
    }
    drop(state);
    let mut kind = gtk::MessageType::Info;
    if restore.is_some_and(|choice| choice.is_active()) {
        match restore_passwords(passwords).await {
            Ok(report) => {
                detail.push_str(&crate::trf!(
                    "\nПаролей добавлено: {}. Уже было в хранилище: {}.",
                    report.added,
                    report.existing
                ));
                if report.failed > 0 {
                    kind = gtk::MessageType::Warning;
                    detail.push_str(&crate::trf!(" Не удалось добавить: {}.", report.failed));
                }
            }
            Err(error) => {
                kind = gtk::MessageType::Warning;
                detail.push_str(&crate::trf!(
                    "\nПароли не восстановлены. {error}",
                    error = error
                ));
            }
        }
    }
    if weak.upgrade().is_none() {
        return;
    }
    message(
        window,
        crate::tr!(IMPORT),
        crate::tr!("Настройки восстановлены"),
        &detail,
        kind,
    );
}

async fn choose_file(
    parent: &gtk::ApplicationWindow,
    action: gtk::FileChooserAction,
    encrypted: bool,
) -> io::Result<Option<PathBuf>> {
    let save = action == gtk::FileChooserAction::Save;
    let (title, accept) = if save {
        (
            crate::tr!("Сохранить копию настроек"),
            crate::tr!("Сохранить"),
        )
    } else {
        (crate::tr!("Выбрать копию настроек"), crate::tr!("Открыть"))
    };
    let dialog = gtk::FileChooserDialog::new(
        Some(title),
        Some(parent),
        action,
        &[
            (crate::tr!("Отмена"), gtk::ResponseType::Cancel),
            (accept, gtk::ResponseType::Accept),
        ],
    );
    dialog.set_modal(true);
    dialog.set_destroy_with_parent(true);
    dialog.set_default_response(gtk::ResponseType::Accept);
    let backups = gtk::FileFilter::new();
    backups.set_name(Some(crate::tr!("Копии настроек")));
    if !save || !encrypted {
        backups.add_pattern("*.ini");
    }
    if !save || encrypted {
        backups.add_pattern("*.ar4ybackup");
    }
    dialog.add_filter(&backups);
    let all = gtk::FileFilter::new();
    all.set_name(Some(crate::tr!("Все файлы")));
    all.add_pattern("*");
    dialog.add_filter(&all);
    if save {
        dialog.set_current_name(if encrypted {
            "ar4yCommander-settings.ar4ybackup"
        } else {
            "ar4yCommander-settings.ini"
        });
    }
    let response = dialog.run_future().await;
    let file = dialog.file();
    dialog.close();
    if response != gtk::ResponseType::Accept {
        return Ok(None);
    }
    file.and_then(|file| file.path())
        .map(Some)
        .ok_or_else(|| io::Error::other(crate::tr!("Выберите файл на локальном диске.")))
}

fn prompt(
    parent: &gtk::ApplicationWindow,
    title: &str,
    text: &str,
    detail: &str,
) -> gtk::MessageDialog {
    let dialog = gtk::MessageDialog::builder()
        .title(title)
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .text(text)
        .secondary_text(detail)
        .build();
    dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
    dialog
}

fn options_box(dialog: &gtk::MessageDialog) -> gtk::Box {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.set_margin_start(20);
    content.set_margin_end(20);
    content.set_margin_top(4);
    content.set_margin_bottom(12);
    dialog.content_area().append(&content);
    content
}

fn choice(content: &gtk::Box, label: &str, parent: Option<&gtk::CheckButton>) -> gtk::CheckButton {
    let button = gtk::CheckButton::with_label(label);
    if let Some(parent) = parent {
        button.set_margin_start(22);
        button.set_sensitive(parent.is_active());
        let weak = button.downgrade();
        parent.connect_toggled(move |parent| {
            if let Some(child) = weak.upgrade() {
                child.set_sensitive(parent.is_active());
                if !parent.is_active() {
                    child.set_active(false);
                }
            }
        });
    }
    content.append(&button);
    button
}

async fn ask_passphrase(
    window: &gtk::ApplicationWindow,
    saving: bool,
) -> Option<Zeroizing<String>> {
    let (title, detail, accept) = if saving {
        (
            crate::tr!("Защитить копию паролем"),
            crate::tr!(
                "Придумайте отдельный пароль из 12 или более символов. Без него копию нельзя открыть."
            ),
            crate::tr!("Зашифровать"),
        )
    } else {
        (
            crate::tr!("Открыть зашифрованную копию"),
            crate::tr!("Введите пароль, который задали при экспорте."),
            crate::tr!("Расшифровать"),
        )
    };
    let dialog = prompt(window, title, title, detail);
    let content = options_box(&dialog);
    let field = |name| {
        let entry = gtk::PasswordEntry::builder()
            .placeholder_text(name)
            .activates_default(true)
            .build();
        entry.update_property(&[gtk::accessible::Property::Label(name)]);
        content.append(&entry);
        entry
    };
    let first = field(crate::tr!("Пароль копии"));
    let confirmation = saving.then(|| field(crate::tr!("Повторите пароль копии")));
    let feedback = gtk::Label::builder().wrap(true).xalign(0.0).build();
    feedback.add_css_class("error");
    feedback.set_visible(false);
    content.append(&feedback);
    dialog
        .add_button(accept, gtk::ResponseType::Accept)
        .add_css_class("suggested-action");
    dialog.set_default_response(gtk::ResponseType::Accept);
    first.grab_focus();
    let result = loop {
        if dialog.run_future().await != gtk::ResponseType::Accept {
            break None;
        }
        let password = first.text();
        let problem = if password.is_empty() || password.len() > 1024 {
            crate::tr!("Введите пароль длиной до 1024 байтов.")
        } else if saving && password.chars().count() < 12 {
            crate::tr!("Введите не менее 12 символов.")
        } else if confirmation
            .as_ref()
            .is_some_and(|entry| entry.text() != password)
        {
            crate::tr!("Пароли не совпадают.")
        } else {
            break Some(Zeroizing::new(password.to_string()));
        };
        feedback.set_text(problem);
        feedback.set_visible(true);
    };
    first.set_text("");
    if let Some(entry) = confirmation {
        entry.set_text("");
    }
    dialog.close();
    result
}

fn failure(parent: &gtk::ApplicationWindow, title: &str, text: &str, error: &io::Error) {
    message(
        parent,
        title,
        text,
        &error.to_string(),
        gtk::MessageType::Error,
    );
}

fn message(
    parent: &gtk::ApplicationWindow,
    title: &str,
    text: &str,
    detail: &str,
    kind: gtk::MessageType,
) {
    let dialog = gtk::MessageDialog::builder()
        .title(title)
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .text(text)
        .secondary_text(detail)
        .message_type(kind)
        .build();
    dialog.add_button(crate::tr!("Готово"), gtk::ResponseType::Close);
    dialog.set_default_response(gtk::ResponseType::Close);
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.present();
}
