use super::*;
use crate::settings::{NetworkFavorite, Settings};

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
        .title("Избранные подключения")
        .transient_for(&window)
        .modal(true)
        .default_width(540)
        .build();
    dialog.add_button("Закрыть", gtk::ResponseType::Close);
    let saved = gtk::ComboBoxText::new();
    let name = gtk::Entry::builder()
        .placeholder_text("Название подключения")
        .build();
    let address = gtk::Entry::builder()
        .placeholder_text("smb://сервер/ресурс или sftp://сервер/папка")
        .build();
    if let Some(location) = state.panes[i]
        .location
        .borrow()
        .as_ref()
        .filter(|location| location.is_transfer_remote())
    {
        address.set_text(&location.file().uri());
    }
    let feedback = gtk::Label::builder().xalign(0.0).wrap(true).build();
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let settings = &state.preferences.settings;
    let refresh = move |saved: &gtk::ComboBoxText, settings: &Settings| {
        saved.remove_all();
        for item in settings.network_favorites() {
            saved.append_text(&item.name);
        }
        saved.set_active(Some(0));
    };
    refresh(&saved, settings);
    for (caption, action) in [("Добавить", 0), ("Открыть", 1), ("Удалить", 2)]
    {
        let button = gtk::Button::with_label(caption);
        let weak = Rc::downgrade(state);
        let dialog = dialog.downgrade();
        let (saved, name, address, feedback) = (
            saved.clone(),
            name.clone(),
            address.clone(),
            feedback.clone(),
        );
        button.connect_clicked(move |_| {
            let Some(state) = weak.upgrade() else { return };
            let settings = &state.preferences.settings;
            let mut favorites = settings.network_favorites();
            if action == 0 {
                let entered = name.text();
                let name = entered.trim();
                let Some(root) = RemoteUri::parse(address.text().trim())
                    .filter(|uri| Location::Remote(uri.clone()).is_transfer_remote())
                else {
                    feedback.set_text("Укажите адрес SMB или SFTP без пароля. Для SFTP можно указать имя пользователя.");
                    return;
                };
                if name.is_empty()
                    || name.len() > 120
                    || name.chars().any(char::is_control)
                    || favorites.len() >= 40
                    || favorites
                        .iter()
                        .any(|item| item.name == name || item.root == root)
                {
                    feedback.set_text(
                        "Введите уникальное название и адрес. Можно сохранить до 40 подключений.",
                    );
                    return;
                }
                favorites.push(NetworkFavorite {
                    name: name.into(),
                    last: root.clone(),
                    root,
                });
            } else {
                let Some(index) = saved
                    .active()
                    .map(|index| index as usize)
                    .filter(|index| *index < favorites.len())
                else {
                    return;
                };
                if action == 1 {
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
                favorites.remove(index);
            }
            settings.set_network_favorites(&favorites);
            feedback.set_text(
                &settings
                    .save()
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_default(),
            );
            refresh(&saved, settings);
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
    content.append(&buttons);
    content.append(&feedback);
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.present();
}

#[cfg(test)]
mod tests {
    use super::*;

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
        }]);
        assert_eq!(settings.network_favorites()[0].last, root);
    }
}
