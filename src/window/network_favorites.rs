use super::*;
use crate::settings::{NetworkFavorite, Settings};

const MAX_FAVORITES: usize = 40;

#[derive(Clone, Copy)]
enum Action {
    Add,
    Save,
    Open,
    Delete,
}

fn parse_favorite(name: &str, address: &str) -> Result<(String, RemoteUri), &'static str> {
    let name = name.trim();
    if name.is_empty()
        || name.len() > 120
        || name.chars().any(char::is_control)
        || address.trim().is_empty()
    {
        return Err(crate::tr!("Укажите название и адрес подключения."));
    }
    let root = RemoteUri::parse(address.trim())
        .filter(|uri| Location::Remote(uri.clone()).is_bookmarkable_remote())
        .ok_or(crate::tr!("Укажите сетевой адрес без пароля: SMB, SFTP, FTP, FTPS, WebDAV, NFS или AFP. Для протоколов с логином можно указать имя пользователя."))?;
    Ok((name.into(), root))
}

fn validate_unique(
    favorites: &[NetworkFavorite],
    editing: Option<usize>,
    name: &str,
    root: &RemoteUri,
) -> Result<(), &'static str> {
    if favorites.len() >= MAX_FAVORITES && editing.is_none() {
        return Err(crate::tr!("Можно сохранить не более 40 подключений."));
    }
    if favorites
        .iter()
        .enumerate()
        .any(|(index, item)| Some(index) != editing && (item.name == name || item.root == *root))
    {
        return Err(crate::tr!(
            "Подключение с таким названием или адресом уже сохранено."
        ));
    }
    Ok(())
}

fn favorite_editor_values(item: &NetworkFavorite) -> (&str, &str, bool) {
    (&item.name, item.root.as_str(), item.pinned)
}

fn edited_favorite(
    existing: &NetworkFavorite,
    name: String,
    root: RemoteUri,
    pinned: bool,
) -> NetworkFavorite {
    let same_root = existing.root == root;
    let last = if same_root {
        existing.last.clone()
    } else {
        root.clone()
    };
    let (resources, dismissed_resources) = if same_root {
        (
            existing.resources.clone(),
            existing.dismissed_resources.clone(),
        )
    } else {
        (Vec::new(), Vec::new())
    };
    NetworkFavorite {
        name,
        root,
        last,
        pinned,
        suppressed: !pinned,
        resources,
        dismissed_resources,
    }
}

fn refresh_list(saved: &gtk::ComboBoxText, settings: &Settings, selected: Option<usize>) {
    saved.remove_all();
    for item in settings.network_favorites() {
        saved.append_text(&item.name);
    }
    saved.set_active(
        selected
            .filter(|index| *index < settings.network_favorites().len())
            .map(|index| index as u32),
    );
}

fn load_selected(
    saved: &gtk::ComboBoxText,
    name: &gtk::Entry,
    address: &gtk::Entry,
    pinned: &gtk::CheckButton,
    settings: &Settings,
) {
    let favorites = settings.network_favorites();
    let Some(item) = saved
        .active()
        .map(|index| index as usize)
        .and_then(|index| favorites.get(index))
    else {
        return;
    };
    let (favorite_name, favorite_address, favorite_pinned) = favorite_editor_values(item);
    name.set_text(favorite_name);
    address.set_text(favorite_address);
    pinned.set_active(favorite_pinned);
}

pub(super) fn remember(settings: &Settings, current: &RemoteUri) -> bool {
    let mut favorites = settings.network_favorites();
    let file = current.file();
    let mut changed = false;
    for favorite in &mut favorites {
        if favorite.last != *current
            && (favorite.root == *current || file.has_prefix(&favorite.root.file()))
        {
            favorite.last = current.clone();
            changed = true;
        }
    }
    if changed {
        settings.set_network_favorites(&favorites);
    }
    changed
}

pub(super) fn open(state: &Rc<Commander>) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let i = state.active.get();
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("Сетевые подключения"))
        .transient_for(&window)
        .modal(true)
        .default_width(620)
        .build();
    dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);

    let saved = gtk::ComboBoxText::new();
    saved.set_tooltip_text(Some(crate::tr!("Сохранённые сетевые подключения")));
    let name = gtk::Entry::builder()
        .placeholder_text(crate::tr!("Название, например Synology NAS"))
        .build();
    let address = gtk::Entry::builder()
        .placeholder_text(crate::tr!(
            "smb://сервер/, sftp://пользователь@сервер/папка, dav://…"
        ))
        .build();
    let pinned = gtk::CheckButton::with_label(crate::tr!("Показывать ярлык на центральной панели"));
    let preset = gtk::Button::with_label(crate::tr!("Шаблон Synology NAS"));
    let feedback = gtk::Label::builder().xalign(0.0).wrap(true).build();
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let keepass =
        gtk::CheckButton::with_label(crate::tr!("Использовать KeePass для паролей SMB и SFTP"));
    let keepass_path = gtk::Entry::builder()
        .placeholder_text(crate::tr!("/home/пользователь/Passwords.kdbx"))
        .hexpand(true)
        .build();
    keepass_path.set_text(
        &settings_keepass_path(state)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    keepass.set_active(state.preferences.settings.keepass_enabled());
    let keepass_keyfile = gtk::Entry::builder()
        .placeholder_text(crate::tr!("/путь/к keyfile (необязательно)"))
        .hexpand(true)
        .build();
    keepass_keyfile.set_text(
        &settings_keepass_keyfile(state)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    let browse_keepass = gtk::Button::with_label(crate::tr!("Выбрать базу…"));
    let browse_keyfile = gtk::Button::with_label(crate::tr!("Выбрать keyfile…"));
    let apply_keepass = gtk::Button::with_label(crate::tr!("Применить KeePass"));
    let forget_master = gtk::Button::with_label(crate::tr!("Забыть мастер-пароль"));
    let keepass_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let create = gtk::Button::with_label(crate::tr!("Создать базу…"));
    keepass_buttons.append(&create);
    {
        let credentials = state.network_credentials.clone();
        let window = window.clone();
        let feedback = feedback.clone();
        let keepass_path = keepass_path.clone();
        let keepass_keyfile = keepass_keyfile.clone();
        let keepass = keepass.clone();
        create.connect_clicked(move |_| {
            let (credentials, window, feedback, keepass_path, keepass_keyfile, keepass) = (
                credentials.clone(),
                window.clone(),
                feedback.clone(),
                keepass_path.clone(),
                keepass_keyfile.clone(),
                keepass.clone(),
            );
            gtk::glib::spawn_future_local(async move {
                let Some(path) = choose_keepass_database(&window, true).await else {
                    return;
                };
                match credentials.create(&window, &path).await {
                    Ok(Some((path, access))) => {
                        keepass.set_active(true);
                        keepass_path.set_text(&path.to_string_lossy());
                        keepass_keyfile.set_text(
                            &access
                                .keyfile()
                                .map(|path| path.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                        );
                        feedback.set_text(crate::tr!("База создана. Нажмите «Применить KeePass»."));
                    }
                    Ok(None) => {}
                    Err(error) => feedback.set_text(&error.to_string()),
                }
            });
        });
    }
    keepass_buttons.append(&apply_keepass);
    keepass_buttons.append(&forget_master);
    let fallback = gtk::CheckButton::with_label(crate::tr!(
        "Разрешить резервное хранилище Secret Service для KeePass"
    ));
    fallback.set_active(state.preferences.settings.keepass_fallback());
    let keepass_hint = gtk::Label::builder()
        .label(crate::tr!("Можно использовать мастер-пароль, keyfile или оба компонента. Данные остаются в памяти 15 минут после разблокировки."))
        .xalign(0.0)
        .wrap(true)
        .css_classes(["dim-label"])
        .build();

    if let Some(location) = state.panes[i]
        .location
        .borrow()
        .as_ref()
        .filter(|location| location.is_bookmarkable_remote())
    {
        if let Some(file) = location.file() {
            address.set_text(&file.uri());
        }
    }

    let settings = &state.preferences.settings;
    refresh_list(&saved, settings, Some(0));
    load_selected(&saved, &name, &address, &pinned, settings);

    let weak = Rc::downgrade(state);
    let (name_for_change, address_for_change, pinned_for_change) =
        (name.clone(), address.clone(), pinned.clone());
    saved.connect_changed(move |saved| {
        if let Some(state) = weak.upgrade() {
            load_selected(
                saved,
                &name_for_change,
                &address_for_change,
                &pinned_for_change,
                &state.preferences.settings,
            );
        }
    });

    let (saved_for_preset, name_for_preset, address_for_preset, pinned_for_preset) =
        (saved.clone(), name.clone(), address.clone(), pinned.clone());
    let feedback_for_preset = feedback.clone();
    preset.connect_clicked(move |_| {
        saved_for_preset.set_active(None);
        name_for_preset.set_text("Synology NAS");
        address_for_preset.set_text("");
        pinned_for_preset.set_active(true);
        feedback_for_preset.set_text(
            crate::tr!("Введите адрес, например smb://192.168.1.10/ или sftp://пользователь@nas.local/. Логин и пароль запросит система."),
        );
        address_for_preset.grab_focus();
    });

    for (caption, action) in [
        (crate::tr!("Добавить"), Action::Add),
        (crate::tr!("Сохранить"), Action::Save),
        (crate::tr!("Открыть"), Action::Open),
        (crate::tr!("Удалить"), Action::Delete),
    ] {
        let button = gtk::Button::with_label(caption);
        let weak = Rc::downgrade(state);
        let dialog = dialog.downgrade();
        let (saved, name, address, pinned, feedback) = (
            saved.clone(),
            name.clone(),
            address.clone(),
            pinned.clone(),
            feedback.clone(),
        );
        button.connect_clicked(move |_| {
            let Some(state) = weak.upgrade() else { return };
            let settings = &state.preferences.settings;
            let mut favorites = settings.network_favorites();
            let selected = saved
                .active()
                .map(|index| index as usize)
                .filter(|index| *index < favorites.len());
            let result = match action {
                Action::Add | Action::Save => {
                    if matches!(action, Action::Save) && selected.is_none() {
                        feedback.set_text(crate::tr!("Выберите подключение для изменения."));
                        return;
                    }
                    let parsed = parse_favorite(name.text().as_str(), address.text().as_str());
                    match parsed {
                        Ok((entered_name, root)) => {
                            let editing = (matches!(action, Action::Save))
                                .then_some(selected)
                                .flatten();
                            if let Err(error) =
                                validate_unique(&favorites, editing, &entered_name, &root)
                            {
                                feedback.set_text(error);
                                return;
                            }
                            let is_pinned = pinned.is_active();
                            match editing {
                                Some(index) => {
                                    favorites[index] = edited_favorite(
                                        &favorites[index],
                                        entered_name,
                                        root,
                                        is_pinned,
                                    );
                                    index
                                }
                                None => {
                                    favorites.push(NetworkFavorite {
                                        name: entered_name,
                                        root: root.clone(),
                                        last: root,
                                        pinned: is_pinned,
                                        suppressed: !is_pinned,
                                        resources: Vec::new(),
                                        dismissed_resources: Vec::new(),
                                    });
                                    favorites.len() - 1
                                }
                            }
                        }
                        Err(error) => {
                            feedback.set_text(error);
                            return;
                        }
                    }
                }
                Action::Open => {
                    let Some(index) = selected else {
                        feedback.set_text(crate::tr!("Выберите сохранённое подключение."));
                        return;
                    };
                    if !state.can_navigate() || state.panes[i].loading.get() {
                        return;
                    }
                    state.navigate(i, Location::Remote(favorites[index].last.clone()));
                    if let Some(dialog) = dialog.upgrade() {
                        dialog.close();
                    }
                    state.focus_pane(i);
                    return;
                }
                Action::Delete => {
                    let Some(index) = selected else {
                        feedback.set_text(crate::tr!("Выберите сохранённое подключение."));
                        return;
                    };
                    favorites.remove(index);
                    index.min(favorites.len().saturating_sub(1))
                }
            };

            settings.set_network_favorites(&favorites);
            let error = settings.save().err();
            feedback.set_text(
                &error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| crate::tr!("Изменения сохранены.").into()),
            );
            refresh_list(&saved, settings, Some(result));
            super::preferences::refresh_navigation(&state);
        });
        buttons.append(&button);
    }

    {
        let browse_window = window.clone();
        let browse_keepass_button = keepass.clone();
        let browse_path = keepass_path.clone();
        let browse_feedback = feedback.clone();
        browse_keepass.connect_clicked(move |_| {
            let window = browse_window.clone();
            let keepass = browse_keepass_button.clone();
            let keepass_path = browse_path.clone();
            let feedback = browse_feedback.clone();
            gtk::glib::spawn_future_local(async move {
                if let Some(path) = choose_keepass_database(&window, false).await {
                    keepass.set_active(true);
                    keepass_path.set_text(&path.to_string_lossy());
                    feedback.set_text(crate::tr!(
                        "Нажмите «Применить KeePass», чтобы проверить базу и запомнить доступ."
                    ));
                }
            });
        });
        let browse_window = window.clone();
        let browse_keepass_button = keepass.clone();
        let browse_keyfile_entry = keepass_keyfile.clone();
        let browse_feedback = feedback.clone();
        browse_keyfile.connect_clicked(move |_| {
            let window = browse_window.clone();
            let keepass = browse_keepass_button.clone();
            let keepass_keyfile = browse_keyfile_entry.clone();
            let feedback = browse_feedback.clone();
            gtk::glib::spawn_future_local(async move {
                if let Some(path) = choose_keepass_keyfile(&window).await {
                    keepass.set_active(true);
                    keepass_keyfile.set_text(&path.to_string_lossy());
                    feedback.set_text(crate::tr!(
                        "Нажмите «Применить KeePass», чтобы проверить базу и keyfile."
                    ));
                }
            });
        });
    }

    {
        let weak = Rc::downgrade(state);
        let window = window.clone();
        let keepass = keepass.clone();
        let keepass_path = keepass_path.clone();
        let keepass_keyfile = keepass_keyfile.clone();
        let feedback = feedback.clone();
        let fallback = fallback.clone();
        apply_keepass.connect_clicked(move |_| {
            let Some(state) = weak.upgrade() else { return };
            let path_text = keepass_path.text().to_string();
            let path =
                (!path_text.trim().is_empty()).then(|| std::path::PathBuf::from(path_text.trim()));
            if keepass.is_active()
                && path
                    .as_ref()
                    .is_none_or(|path| !path.is_absolute() || !regular_file(path))
            {
                feedback.set_text(crate::tr!(
                    "Выберите существующую базу KeePass в формате KDBX4."
                ));
                return;
            }
            let keyfile_text = keepass_keyfile.text().to_string();
            let keyfile = (!keyfile_text.trim().is_empty())
                .then(|| std::path::PathBuf::from(keyfile_text.trim()));
            if keyfile.as_ref().is_some_and(|path| {
                crate::settings::valid_keepass_keyfile_path(path.to_str().unwrap_or_default())
                    .is_none()
                    || !regular_file(path)
            }) {
                feedback.set_text(crate::tr!("Выберите существующий локальный keyfile."));
                return;
            }
            let settings = &state.preferences.settings;
            settings.set_keepass_database(path.as_deref());
            settings.set_keepass_keyfile(keyfile.as_deref());
            settings.set_keepass_fallback(fallback.is_active());
            settings.set_keepass_enabled(keepass.is_active());
            if let Err(error) = settings.save() {
                feedback.set_text(&error.to_string());
                return;
            }
            if !keepass.is_active() {
                state.network_credentials.forget_master();
                feedback.set_text(crate::tr!(
                    "KeePass отключён. Пароли будут храниться в системном хранилище."
                ));
                return;
            }
            let window = window.clone();
            let feedback = feedback.clone();
            let settings = settings.clone();
            let credentials = state.network_credentials.clone();
            gtk::glib::spawn_future_local(async move {
                feedback.set_text(crate::tr!("Проверяю базу KeePass…"));
                match credentials.unlock(&settings, &window).await {
                    Ok(()) => feedback.set_text(crate::tr!(
                        "KeePass подключён. Мастер-пароль сохранён только в памяти."
                    )),
                    Err(error) => feedback.set_text(&error.to_string()),
                }
            });
        });
    }

    {
        let credentials = state.network_credentials.clone();
        let feedback = feedback.clone();
        forget_master.connect_clicked(move |_| {
            credentials.forget_master();
            feedback.set_text(crate::tr!("Мастер-пароль KeePass удалён из памяти."));
        });
    }

    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    content.append(&saved);
    content.append(&name);
    content.append(&address);
    content.append(&pinned);
    content.append(&preset);
    content.append(&buttons);
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    content.append(
        &gtk::Label::builder()
            .label("KeePass")
            .xalign(0.0)
            .css_classes(["heading"])
            .build(),
    );
    content.append(&keepass);
    let keepass_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    keepass_row.append(&keepass_path);
    keepass_row.append(&browse_keepass);
    content.append(&keepass_row);
    let keyfile_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    keyfile_row.append(&keepass_keyfile);
    keyfile_row.append(&browse_keyfile);
    content.append(&keyfile_row);
    content.append(&keepass_buttons);
    content.append(&fallback);
    content.append(&keepass_hint);
    content.append(&feedback);
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.present();
}

fn settings_keepass_path(state: &Commander) -> Option<std::path::PathBuf> {
    state.preferences.settings.keepass_database()
}

fn settings_keepass_keyfile(state: &Commander) -> Option<std::path::PathBuf> {
    state.preferences.settings.keepass_keyfile()
}

fn regular_file(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

pub(super) async fn choose_keepass_keyfile(
    window: &gtk::ApplicationWindow,
) -> Option<std::path::PathBuf> {
    let dialog = gtk::FileChooserDialog::new(
        Some(crate::tr!("Выберите keyfile")),
        Some(window),
        gtk::FileChooserAction::Open,
        &[
            (crate::tr!("Отмена"), gtk::ResponseType::Cancel),
            (crate::tr!("Выбрать"), gtk::ResponseType::Accept),
        ],
    );
    dialog.set_modal(true);
    let filter = gtk::FileFilter::new();
    filter.set_name(Some(crate::tr!("Файлы keyfile (любое расширение)")));
    filter.add_pattern("*");
    dialog.add_filter(&filter);
    let result = dialog.run_future().await;
    let path = (result == gtk::ResponseType::Accept)
        .then(|| dialog.file())
        .flatten()
        .and_then(|file| file.path());
    dialog.close();
    path
}

pub(super) async fn choose_keepass_database(
    window: &gtk::ApplicationWindow,
    save: bool,
) -> Option<std::path::PathBuf> {
    let dialog = gtk::FileChooserDialog::new(
        Some(crate::tr!("Выберите базу KeePass")),
        Some(window),
        if save {
            gtk::FileChooserAction::Save
        } else {
            gtk::FileChooserAction::Open
        },
        &[
            (crate::tr!("Отмена"), gtk::ResponseType::Cancel),
            (crate::tr!("Выбрать"), gtk::ResponseType::Accept),
        ],
    );
    dialog.set_modal(true);
    if save {
        dialog.set_current_name("passwords.kdbx");
    }
    let filter = gtk::FileFilter::new();
    filter.set_name(Some(crate::tr!("Базы KeePass (*.kdbx)")));
    filter.add_pattern("*.kdbx");
    filter.add_pattern("*.KDBX");
    dialog.add_filter(&filter);
    let result = dialog.run_future().await;
    let path = (result == gtk::ResponseType::Accept)
        .then(|| dialog.file())
        .flatten()
        .and_then(|file| file.path());
    dialog.close();
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::NetworkResource;

    fn favorite(name: &str, address: &str, pinned: bool) -> NetworkFavorite {
        let root = RemoteUri::parse(address).unwrap();
        NetworkFavorite {
            name: name.into(),
            last: root.clone(),
            root,
            pinned,
            suppressed: false,
            resources: Vec::new(),
            dismissed_resources: Vec::new(),
        }
    }

    #[test]
    fn only_remembers_folders_inside_the_favorite() {
        let settings = Settings::load();
        let root = RemoteUri::parse("sftp://example.invalid/team").unwrap();
        let child = RemoteUri::parse("sftp://example.invalid/team/docs").unwrap();
        let outside = RemoteUri::parse("sftp://example.invalid/team-other").unwrap();
        settings.set_network_favorites(&[NetworkFavorite {
            name: "Team".into(),
            last: root.clone(),
            root,
            pinned: true,
            suppressed: false,
            resources: Vec::new(),
            dismissed_resources: Vec::new(),
        }]);
        assert!(!remember(&settings, &outside));
        assert!(remember(&settings, &child));
        assert_eq!(settings.network_favorites()[0].last, child);
    }

    #[test]
    fn an_unrelated_saved_folder_falls_back_to_the_root() {
        let settings = Settings::load();
        let root = RemoteUri::parse("smb://example.invalid/share").unwrap();
        let last = RemoteUri::parse("smb://other.invalid/share/nested").unwrap();
        settings.set_network_favorites(&[NetworkFavorite {
            name: "Share".into(),
            root: root.clone(),
            last,
            pinned: false,
            suppressed: false,
            resources: Vec::new(),
            dismissed_resources: Vec::new(),
        }]);
        assert_eq!(settings.network_favorites()[0].last, root);
    }

    #[test]
    fn remembered_resources_survive_settings_round_trip() {
        let settings = Settings::load();
        let root = RemoteUri::parse("smb://example.invalid/").unwrap();
        let downloads = RemoteUri::parse("smb://example.invalid/Downloads").unwrap();
        let archive = RemoteUri::parse("smb://example.invalid/Archive").unwrap();
        settings.set_network_favorites(&[NetworkFavorite {
            name: "Synology NAS".into(),
            root: root.clone(),
            last: root,
            pinned: true,
            suppressed: true,
            resources: vec![NetworkResource {
                name: "Downloads".into(),
                uri: downloads,
            }],
            dismissed_resources: vec![archive],
        }]);
        let restored = settings.network_favorites();
        assert_eq!(restored[0].resources[0].name, "Downloads");
        assert!(restored[0].suppressed);
        assert_eq!(
            restored[0].dismissed_resources[0].as_str(),
            "smb://example.invalid/Archive"
        );
    }

    #[test]
    fn validates_synology_smb_roots_and_rejects_duplicates() {
        let (name, root) = parse_favorite(" Synology NAS ", " smb://nas.local/ ").unwrap();
        assert_eq!(name, "Synology NAS");
        assert_eq!(root.as_str(), "smb://nas.local/");
        let favorites = [favorite("Synology NAS", "smb://nas.local/", true)];
        assert!(validate_unique(&favorites, None, &name, &root).is_err());
        assert!(validate_unique(&favorites, Some(0), &name, &root).is_ok());
        assert!(parse_favorite("SFTP", "sftp://user:secret@host/path").is_err());
    }

    #[test]
    fn editing_a_favorite_uses_its_root_and_preserves_discovery_state() {
        let root = RemoteUri::parse("smb://nas.local/").unwrap();
        let last = RemoteUri::parse("smb://nas.local/Downloads").unwrap();
        let item = NetworkFavorite {
            name: "Synology NAS".into(),
            root: root.clone(),
            last,
            pinned: true,
            suppressed: false,
            resources: vec![NetworkResource {
                name: "Downloads".into(),
                uri: RemoteUri::parse("smb://nas.local/Downloads").unwrap(),
            }],
            dismissed_resources: vec![RemoteUri::parse("smb://nas.local/Archive").unwrap()],
        };

        assert_eq!(
            favorite_editor_values(&item),
            ("Synology NAS", root.as_str(), true)
        );
        let edited = edited_favorite(&item, "Work NAS".into(), root, false);
        assert_eq!(edited.name, "Work NAS");
        assert!(!edited.pinned);
        assert_eq!(edited.resources.len(), 1);
        assert_eq!(edited.resources[0].name, "Downloads");
        assert_eq!(edited.dismissed_resources, item.dismissed_resources);
    }

    #[test]
    fn changing_the_root_clears_folder_state_from_the_previous_server() {
        let original = favorite("Old NAS", "smb://old.local/", true);
        let new_root = RemoteUri::parse("smb://new.local/").unwrap();
        let mut original = original;
        original
            .dismissed_resources
            .push(RemoteUri::parse("smb://old.local/Archive").unwrap());

        let edited = edited_favorite(&original, "New NAS".into(), new_root.clone(), true);

        assert_eq!(edited.root, new_root);
        assert_eq!(edited.last, new_root);
        assert!(edited.resources.is_empty());
        assert!(edited.dismissed_resources.is_empty());
    }
}
