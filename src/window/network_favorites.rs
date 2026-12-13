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
        return Err("Укажите название и адрес подключения.");
    }
    let root = RemoteUri::parse(address.trim())
        .filter(|uri| Location::Remote(uri.clone()).is_bookmarkable_remote())
        .ok_or("Укажите сервер SMB, ресурс SMB или адрес SFTP без пароля. Для SFTP можно указать имя пользователя.")?;
    Ok((name.into(), root))
}

fn validate_unique(
    favorites: &[NetworkFavorite],
    editing: Option<usize>,
    name: &str,
    root: &RemoteUri,
) -> Result<(), &'static str> {
    if favorites.len() >= MAX_FAVORITES && editing.is_none() {
        return Err("Можно сохранить не более 40 подключений.");
    }
    if favorites
        .iter()
        .enumerate()
        .any(|(index, item)| Some(index) != editing && (item.name == name || item.root == *root))
    {
        return Err("Подключение с таким названием или адресом уже сохранено.");
    }
    Ok(())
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
    name.set_text(&item.name);
    address.set_text(item.last.as_str());
    pinned.set_active(item.pinned);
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
        .title("Сетевые подключения")
        .transient_for(&window)
        .modal(true)
        .default_width(620)
        .build();
    dialog.add_button("Закрыть", gtk::ResponseType::Close);

    let saved = gtk::ComboBoxText::new();
    saved.set_tooltip_text(Some("Сохранённые подключения SMB и SFTP"));
    let name = gtk::Entry::builder()
        .placeholder_text("Название, например Synology NAS")
        .build();
    let address = gtk::Entry::builder()
        .placeholder_text("smb://сервер/ или sftp://пользователь@сервер/папка")
        .build();
    let pinned = gtk::CheckButton::with_label("Показывать ярлык на центральной панели");
    let preset = gtk::Button::with_label("Шаблон Synology NAS");
    let feedback = gtk::Label::builder().xalign(0.0).wrap(true).build();
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);

    if let Some(location) = state.panes[i]
        .location
        .borrow()
        .as_ref()
        .filter(|location| location.is_bookmarkable_remote())
    {
        address.set_text(&location.file().uri());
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
            "Введите адрес NAS, например smb://192.168.1.10/ или smb://nas.local/. Логин и пароль запросит система.",
        );
        address_for_preset.grab_focus();
    });

    for (caption, action) in [
        ("Добавить", Action::Add),
        ("Сохранить", Action::Save),
        ("Открыть", Action::Open),
        ("Удалить", Action::Delete),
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
                        feedback.set_text("Выберите подключение для изменения.");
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
                                    let last = if favorites[index].root == root {
                                        favorites[index].last.clone()
                                    } else {
                                        root.clone()
                                    };
                                    favorites[index] = NetworkFavorite {
                                        name: entered_name,
                                        root,
                                        last,
                                        pinned: is_pinned,
                                    };
                                    index
                                }
                                None => {
                                    favorites.push(NetworkFavorite {
                                        name: entered_name,
                                        root: root.clone(),
                                        last: root,
                                        pinned: is_pinned,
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
                        feedback.set_text("Выберите сохранённое подключение.");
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
                        feedback.set_text("Выберите сохранённое подключение.");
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
                    .unwrap_or_else(|| "Изменения сохранены.".into()),
            );
            refresh_list(&saved, settings, Some(result));
            super::preferences::refresh_navigation(&state);
        });
        buttons.append(&button);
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
    content.append(&feedback);
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn favorite(name: &str, address: &str, pinned: bool) -> NetworkFavorite {
        let root = RemoteUri::parse(address).unwrap();
        NetworkFavorite {
            name: name.into(),
            last: root.clone(),
            root,
            pinned,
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
        }]);
        assert_eq!(settings.network_favorites()[0].last, root);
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
}
