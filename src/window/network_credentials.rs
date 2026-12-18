use std::{
    cell::{Cell, RefCell},
    io,
    path::{Path, PathBuf},
    rc::Rc,
};

use gtk::{gio, glib, prelude::*};
use zeroize::Zeroizing;

use crate::{
    locations::RemoteUri,
    settings::{
        NetworkCredential, Settings, lookup_system_password, network_keepass, store_system_password,
    },
};

#[derive(Default)]
pub(super) struct Manager {
    session: RefCell<Option<Session>>,
}

struct Session {
    token: Rc<()>,
    unlocked: std::time::Instant,
    path: PathBuf,
    master: Zeroizing<String>,
}

impl Manager {
    pub(super) fn forget_master(&self) {
        self.session.borrow_mut().take();
    }

    fn cached_master(&self, path: &Path) -> Option<Zeroizing<String>> {
        self.session
            .borrow()
            .as_ref()
            .filter(|session| session.path == path && session.unlocked.elapsed().as_secs() < 900)
            .map(|session| session.master.clone())
    }

    pub(super) async fn lookup(
        self: &Rc<Self>,
        settings: &Settings,
        window: &gtk::ApplicationWindow,
        address: &RemoteUri,
    ) -> Option<NetworkCredential> {
        if settings.keepass_enabled() {
            if let Some(path) = settings.keepass_database() {
                match self.keepass_lookup(window, path, address).await {
                    Ok(Some(credential)) => return Some(credential),
                    Ok(None) => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => return None,
                    Err(error) => warning(
                        window,
                        "KeePass недоступен",
                        "Не удалось получить пароль из выбранной базы.",
                        &error.to_string(),
                    ),
                }
            }
        }
        if settings.keepass_enabled() && !settings.keepass_fallback() {
            return None;
        }
        lookup_system_password(address).await.ok().flatten()
    }

    pub(super) async fn store(
        self: &Rc<Self>,
        settings: &Settings,
        window: &gtk::ApplicationWindow,
        address: &RemoteUri,
        credential: &NetworkCredential,
    ) -> io::Result<()> {
        if !settings.password_store_chosen() {
            let Some(provider) = choose_provider(window).await else {
                return Ok(());
            };
            match provider {
                0..=2 => {
                    let path = match provider {
                        0 => network_keepass::default_path(),
                        1 => {
                            let Some(path) =
                                super::network_favorites::choose_keepass_database(window, true)
                                    .await
                            else {
                                return Ok(());
                            };
                            path
                        }
                        _ => {
                            let Some(path) =
                                super::network_favorites::choose_keepass_database(window, false)
                                    .await
                            else {
                                return Ok(());
                            };
                            path
                        }
                    };
                    if provider == 2 || (provider == 0 && path.try_exists()?) {
                        if self.ensure_master(window, &path).await?.is_none() {
                            return Ok(());
                        }
                    } else if !self.create(window, &path).await? {
                        return Ok(());
                    }
                    settings.set_keepass_database(Some(&path));
                    settings.set_keepass_enabled(true);
                    settings.set_keepass_fallback(false);
                }
                3 => {
                    store_system_password(address, credential).await?;
                    settings.set_keepass_enabled(false);
                    return settings.save();
                }
                _ => return Ok(()),
            }
            settings.save()?;
        }
        let mut keepass_problem = None;
        if settings.keepass_enabled() {
            if let Some(path) = settings.keepass_database() {
                match self.ensure_master(window, &path).await {
                    Ok(Some(master)) => {
                        let path_for_save = path.clone();
                        let address_for_save = address.clone();
                        let credential_for_save = credential.clone();
                        let saved = gio::spawn_blocking(move || {
                            network_keepass::store_password(
                                &path_for_save,
                                &master,
                                &address_for_save,
                                &credential_for_save,
                            )
                        })
                        .await
                        .unwrap_or_else(|_| {
                            Err(io::Error::other("Сбой фонового сохранения KeePass."))
                        });
                        if saved.is_ok() {
                            return Ok(());
                        }
                        keepass_problem = Some(saved.unwrap_err().to_string());
                    }
                    Ok(None) => {
                        keepass_problem = Some("Мастер-пароль KeePass не введён.".into());
                    }
                    Err(error) => keepass_problem = Some(error.to_string()),
                }
            }
        }
        if settings.keepass_enabled() && !settings.keepass_fallback() {
            return Err(io::Error::other(
                keepass_problem.unwrap_or_else(|| "Не выбрана база KeePass".into()),
            ));
        }
        store_system_password(address, credential).await?;
        if let Some(problem) = keepass_problem {
            warning(
                window,
                "Пароль сохранён в системном хранилище",
                "KeePass не использован. Пароль сохранён через Secret Service.",
                &problem,
            );
        }
        Ok(())
    }

    pub(super) async fn create(
        self: &Rc<Self>,
        window: &gtk::ApplicationWindow,
        path: &Path,
    ) -> io::Result<bool> {
        if crate::settings::valid_keepass_path(path.to_str().unwrap_or_default()).is_none() {
            return Err(io::Error::other(
                "Выберите локальный файл с расширением .kdbx.",
            ));
        }
        let Some(master) = ask_master_password(window, path, true).await? else {
            return Ok(false);
        };
        let key = master.clone();
        let target = path.to_owned();
        gio::spawn_blocking(move || network_keepass::create_database(&target, &key))
            .await
            .map_err(|_| io::Error::other("Не удалось создать базу."))??;
        self.remember(path, &master);
        Ok(true)
    }

    pub(super) async fn unlock(
        self: &Rc<Self>,
        settings: &Settings,
        window: &gtk::ApplicationWindow,
    ) -> io::Result<()> {
        let path = settings
            .keepass_database()
            .ok_or_else(|| io::Error::other("Выберите существующую базу KeePass .kdbx."))?;
        self.ensure_master(window, &path)
            .await?
            .map(drop)
            .ok_or_else(|| io::Error::other("Мастер-пароль KeePass не введён."))
    }

    pub(super) async fn mount(
        self: &Rc<Self>,
        settings: &Settings,
        window: &gtk::ApplicationWindow,
        address: &RemoteUri,
    ) -> Result<(), String> {
        let saved = self.lookup(settings, window, address).await;
        let operation = gio::MountOperation::new();
        operation.set_anonymous(false);
        operation.set_password_save(gio::PasswordSave::Never);
        if let Some(credential) = &saved {
            apply_credential(&operation, credential);
        }

        let supplied = Rc::new(RefCell::new(None::<NetworkCredential>));
        let save_requested = Rc::new(Cell::new(false));
        let first_ask = Rc::new(Cell::new(true));
        let asking = Rc::new(Cell::new(false));
        let saved_for_signal = saved.clone();
        let supplied_for_signal = supplied.clone();
        let save_for_signal = save_requested.clone();
        let asking_for_signal = asking.clone();
        let window_for_signal = window.clone();
        connect_password_prompt(
            &operation,
            move |operation, message, default_user, default_domain, flags| {
                if first_ask.replace(false) {
                    if let Some(credential) = saved_for_signal.clone() {
                        apply_credential(operation, &credential);
                        supplied_for_signal.borrow_mut().replace(credential);
                        save_for_signal.set(false);
                        operation.reply(gio::MountOperationResult::Handled);
                        return;
                    }
                }
                if asking_for_signal.replace(true) {
                    operation.reply(gio::MountOperationResult::Aborted);
                    return;
                }
                let operation = operation.clone();
                let supplied = supplied_for_signal.clone();
                let save_requested = save_for_signal.clone();
                let asking = asking_for_signal.clone();
                let window = window_for_signal.clone();
                let message = message.to_string();
                let default_user = default_user.to_string();
                let default_domain = default_domain.to_string();
                glib::spawn_future_local(async move {
                    let answer = ask_network_credential(
                        &window,
                        &message,
                        &default_user,
                        &default_domain,
                        flags,
                    )
                    .await;
                    asking.set(false);
                    match answer {
                        Some((credential, save)) => {
                            apply_credential(&operation, &credential);
                            supplied.borrow_mut().replace(credential);
                            save_requested.set(save);
                            operation.reply(gio::MountOperationResult::Handled);
                        }
                        None => operation.reply(gio::MountOperationResult::Aborted),
                    }
                });
            },
        );

        match address
            .file()
            .mount_enclosing_volume_future(gio::MountMountFlags::NONE, Some(&operation))
            .await
        {
            Ok(()) => {}
            Err(error) if error.matches(gio::IOErrorEnum::AlreadyMounted) => {}
            Err(error) => return Err(error.to_string()),
        }

        if save_requested.get() {
            let credential = supplied.borrow().clone();
            if let Some(credential) = credential {
                if let Err(error) = self.store(settings, window, address, &credential).await {
                    warning(
                        window,
                        "Пароль не сохранён",
                        "Подключение установлено. Проверьте настройки хранилища.",
                        &error.to_string(),
                    );
                }
            }
        }
        Ok(())
    }

    async fn keepass_lookup(
        self: &Rc<Self>,
        window: &gtk::ApplicationWindow,
        path: std::path::PathBuf,
        address: &RemoteUri,
    ) -> io::Result<Option<NetworkCredential>> {
        for attempt in 0..2 {
            let cached = self.cached_master(&path).is_some();
            let Some(master) = self.ensure_master(window, &path).await? else {
                return Ok(None);
            };
            let path_for_read = path.clone();
            let address_for_read = address.clone();
            let result = gio::spawn_blocking(move || {
                network_keepass::lookup_accounts(&path_for_read, &master, &address_for_read)
            })
            .await
            .unwrap_or_else(|_| Err(io::Error::other("Сбой фонового чтения KeePass.")));
            match result {
                Err(_) if cached && attempt == 0 => self.forget_master(),
                Ok(mut accounts) if accounts.len() > 1 => {
                    let dialog = gtk::Dialog::builder()
                        .title("Учётная запись KeePass")
                        .transient_for(window)
                        .modal(true)
                        .build();
                    let choices = gtk::ComboBoxText::new();
                    for account in &accounts {
                        let login = account.username.as_deref().unwrap_or("Без логина");
                        let label = account.domain.as_deref().map_or_else(
                            || login.to_owned(),
                            |domain| format!("{domain} / {login}"),
                        );
                        choices.append_text(&label);
                    }
                    choices.set_active(Some(0));
                    dialog.content_area().append(&choices);
                    dialog.add_button("Ввести вручную", gtk::ResponseType::Cancel);
                    dialog.add_button("Выбрать", gtk::ResponseType::Accept);
                    let response = dialog.run_future().await;
                    dialog.close();
                    let Some(index) = choices
                        .active()
                        .filter(|_| response == gtk::ResponseType::Accept)
                    else {
                        return Err(io::Error::from(io::ErrorKind::Interrupted));
                    };
                    return Ok(Some(accounts.swap_remove(index as usize)));
                }
                Ok(mut accounts) => return Ok(accounts.pop()),
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("KeePass не разблокирован."))
    }

    pub(super) fn remember(self: &Rc<Self>, path: &Path, master: &Zeroizing<String>) {
        let token = Rc::new(());
        let weak = Rc::downgrade(self);
        glib::timeout_add_seconds_local_once(900, {
            let token = token.clone();
            move || {
                if let Some(manager) = weak.upgrade() {
                    if manager
                        .session
                        .borrow()
                        .as_ref()
                        .is_some_and(|s| Rc::ptr_eq(&s.token, &token))
                    {
                        manager.forget_master();
                    }
                }
            }
        });
        *self.session.borrow_mut() = Some(Session {
            token,
            unlocked: std::time::Instant::now(),
            path: path.to_path_buf(),
            master: master.clone(),
        });
    }

    pub(super) async fn ensure_master(
        self: &Rc<Self>,
        window: &gtk::ApplicationWindow,
        path: &std::path::Path,
    ) -> io::Result<Option<Zeroizing<String>>> {
        if let Some(master) = self.cached_master(path) {
            return Ok(Some(master));
        }
        for _ in 0..3 {
            let Some(master) = ask_master_password(window, path, false).await? else {
                return Ok(None);
            };
            let path_for_validate = path.to_path_buf();
            let attempt = master.clone();
            let valid = gio::spawn_blocking(move || {
                network_keepass::validate_database(&path_for_validate, &attempt)
            })
            .await
            .unwrap_or_else(|_| Err(io::Error::other("Сбой фоновой проверки KeePass.")));
            if valid.is_ok() {
                self.remember(path, &master);
                return Ok(Some(master));
            }
            warning(
                window,
                "Не удалось открыть KeePass",
                "Проверьте мастер-пароль и формат базы KDBX4. Попробуйте ещё раз.",
                &valid.unwrap_err().to_string(),
            );
        }
        Err(io::Error::other("KeePass не разблокирован."))
    }
}

fn connect_password_prompt(
    operation: &gio::MountOperation,
    prompt: impl Fn(&gio::MountOperation, &str, &str, &str, gio::AskPasswordFlags) + 'static,
) {
    operation.connect_ask_password(move |op, message, user, domain, flags| {
        // The default handler schedules UNHANDLED before the GTK dialog can answer.
        op.stop_signal_emission_by_name("ask-password");
        prompt(op, message, user, domain, flags);
    });
}

#[test]
fn async_password_prompt_waits_for_explicit_reply() {
    let context = glib::MainContext::new();
    context
        .with_thread_default(|| {
            let op = gio::MountOperation::new();
            let replies = Rc::new(RefCell::new(Vec::new()));
            let events = replies.clone();
            op.connect_reply(move |_, result| events.borrow_mut().push(result));
            connect_password_prompt(&op, |_, _, _, _, _| {});
            op.emit_by_name::<()>(
                "ask-password",
                &[&"SMB", &"", &"", &gio::AskPasswordFlags::NEED_PASSWORD],
            );
            while context.iteration(false) {}
            assert!(replies.borrow().is_empty());
            op.reply(gio::MountOperationResult::Handled);
            assert_eq!(*replies.borrow(), [gio::MountOperationResult::Handled]);
        })
        .unwrap();
}

fn apply_credential(operation: &gio::MountOperation, credential: &NetworkCredential) {
    operation.set_username(credential.username.as_deref());
    operation.set_domain(credential.domain.as_deref());
    operation.set_password(Some(&credential.password));
    operation.set_password_save(gio::PasswordSave::Never);
}

async fn choose_provider(window: &gtk::ApplicationWindow) -> Option<u32> {
    let dialog = gtk::Dialog::builder()
        .title("Хранение паролей SMB и SFTP")
        .transient_for(window)
        .modal(true)
        .default_width(460)
        .build();
    let content = dialog.content_area();
    content.set_spacing(10);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    let list = gtk::ComboBoxText::new();
    for label in [
        "Встроенная база KeePass",
        "Создать базу KeePass в другой папке…",
        "Подключить существующую базу KeePass…",
        "Системное хранилище Secret Service",
    ] {
        list.append_text(label);
    }
    list.set_active(Some(0));
    content.append(&list);
    content.append(&gtk::Label::builder().wrap(true).xalign(0.0).label(format!("Выбор сохранится для следующих подключений. KeePassXC устанавливать не требуется.\nВстроенная база — {}",network_keepass::default_path().display())).build());
    if gio::AppInfo::default_for_uri_scheme("appstream").is_some() {
        content.append(&gtk::LinkButton::with_label(
            "appstream://org.keepassxc.KeePassXC",
            "KeePassXC в магазине приложений",
        ));
    }
    dialog.add_button("Не сохранять", gtk::ResponseType::Cancel);
    dialog.add_button("Продолжить", gtk::ResponseType::Accept);
    let answer = dialog.run_future().await;
    dialog.close();
    list.active()
        .filter(|_| answer == gtk::ResponseType::Accept)
}

pub(super) async fn ask_master_password(
    window: &gtk::ApplicationWindow,
    path: &std::path::Path,
    creating: bool,
) -> io::Result<Option<Zeroizing<String>>> {
    let dialog = gtk::Dialog::builder()
        .title(if creating {
            "Создать базу KeePass"
        } else {
            "Мастер-пароль KeePass"
        })
        .transient_for(window)
        .modal(true)
        .default_width(440)
        .build();
    dialog.add_button("Отмена", gtk::ResponseType::Cancel);
    dialog
        .add_button(
            if creating {
                "Создать"
            } else {
                "Разблокировать"
            },
            gtk::ResponseType::Accept,
        )
        .add_css_class("suggested-action");
    dialog.set_default_response(gtk::ResponseType::Accept);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let detail = gtk::Label::builder()
        .label(format!(
            "База: {}",
            path.file_name()
                .map(|name| name.to_string_lossy())
                .unwrap_or_else(|| path.to_string_lossy())
        ))
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    let password = gtk::PasswordEntry::builder()
        .placeholder_text("Мастер-пароль")
        .activates_default(true)
        .show_peek_icon(true)
        .build();
    password.update_property(&[gtk::accessible::Property::Label("Мастер-пароль KeePass")]);
    let note = gtk::Label::builder()
        .label(if creating {
            "Не менее 12 символов. Без мастер-пароля восстановить базу нельзя."
        } else {
            "Мастер-пароль остаётся в памяти до 15 минут."
        })
        .xalign(0.0)
        .wrap(true)
        .build();
    content.append(&detail);
    content.append(&password);
    let repeat = gtk::PasswordEntry::builder()
        .placeholder_text("Повторите мастер-пароль")
        .activates_default(true)
        .build();
    if creating {
        content.append(&repeat);
    }
    content.append(&note);
    password.grab_focus();
    let response = loop {
        let answer = dialog.run_future().await;
        if answer != gtk::ResponseType::Accept || !creating {
            break answer;
        }
        if password.text().chars().count() < 12 || password.text().len() > 1024 {
            note.set_text("Введите не менее 12 символов и не более 1024 байтов.");
        } else if password.text() != repeat.text() {
            note.set_text("Пароли не совпадают.");
        } else {
            break answer;
        }
    };
    repeat.set_text("");
    let master = (response == gtk::ResponseType::Accept)
        .then(|| password.text().to_string())
        .filter(|password| !password.is_empty() && password.len() <= 1024)
        .map(Zeroizing::new);
    password.set_text("");
    dialog.close();
    if response == gtk::ResponseType::Accept && master.is_none() {
        return Err(io::Error::other(
            "Введите мастер-пароль длиной до 1024 байтов.",
        ));
    }
    Ok(master)
}

async fn ask_network_credential(
    window: &gtk::ApplicationWindow,
    message: &str,
    default_user: &str,
    default_domain: &str,
    flags: gio::AskPasswordFlags,
) -> Option<(NetworkCredential, bool)> {
    let dialog = gtk::Dialog::builder()
        .title("Пароль сетевого подключения")
        .transient_for(window)
        .modal(true)
        .default_width(460)
        .build();
    dialog.add_button("Отмена", gtk::ResponseType::Cancel);
    dialog
        .add_button("Подключиться", gtk::ResponseType::Accept)
        .add_css_class("suggested-action");
    dialog.set_default_response(gtk::ResponseType::Accept);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let detail = gtk::Label::builder()
        .label(if message.is_empty() {
            "Введите учетные данные для подключения."
        } else {
            message
        })
        .xalign(0.0)
        .wrap(true)
        .build();
    content.append(&detail);
    let username = gtk::Entry::builder()
        .placeholder_text("Имя пользователя")
        .text(default_user)
        .build();
    username.update_property(&[gtk::accessible::Property::Label("Имя пользователя")]);
    let domain = gtk::Entry::builder()
        .placeholder_text("Домен (необязательно)")
        .text(default_domain)
        .build();
    domain.update_property(&[gtk::accessible::Property::Label("Домен")]);
    let password = gtk::PasswordEntry::builder()
        .placeholder_text("Пароль")
        .activates_default(true)
        .show_peek_icon(true)
        .build();
    password.update_property(&[gtk::accessible::Property::Label("Пароль")]);
    content.append(&username);
    if flags.contains(gio::AskPasswordFlags::NEED_DOMAIN) {
        content.append(&domain);
    }
    content.append(&password);
    let save = gtk::CheckButton::with_label("Сохранить пароль для следующих подключений");
    save.set_active(true);
    content.append(&save);
    username.grab_focus();
    loop {
        if dialog.run_future().await != gtk::ResponseType::Accept {
            dialog.close();
            return None;
        }
        let password_text = password.text().to_string();
        if password_text.is_empty() || password_text.len() > 4096 {
            warning(
                window,
                "Проверьте пароль",
                "Пароль не должен быть пустым и не может превышать 4096 байтов.",
                "",
            );
            password.grab_focus();
            continue;
        }
        let credential = NetworkCredential {
            username: (!username.text().is_empty()).then(|| username.text().to_string()),
            domain: (!domain.text().is_empty()).then(|| domain.text().to_string()),
            password: Zeroizing::new(password_text),
        };
        password.set_text("");
        dialog.close();
        return Some((credential, save.is_active()));
    }
}

fn warning(window: &gtk::ApplicationWindow, title: &str, text: &str, detail: &str) {
    let dialog = gtk::MessageDialog::builder()
        .title(title)
        .transient_for(window)
        .modal(true)
        .text(text)
        .secondary_text(detail)
        .message_type(gtk::MessageType::Warning)
        .build();
    dialog.add_button("Готово", gtk::ResponseType::Close);
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.present();
}
