use std::{
    fs,
    io::{self, Read},
    path::Path,
};

use rustix::fs::{Mode, OFlags};

use super::{
    LAYOUT_KEYS, MAX_SETTINGS_BYTES, OptionId, RAIL_WIDTH_KEY, SEARCH_VALUE_COUNT, Settings,
    TEXT_COLOR_KEY, WINDOW_TRANSPARENCY_KEY, WindowLayout, options, write_private,
};
use crate::{
    theme::TextColor,
    workspace::{self, Folder, Workspace},
};
use gtk::glib;

mod encrypted;
pub use encrypted::EncryptedBackup;

const HEADER: &str = "ar4yCommander backup";
const VERSION: i32 = 1;
const NETWORK_GROUP: &str = "Network favorite ";
const SHORTCUTS: [&str; 7] = ["view", "edit", "copy", "move", "folder", "trash", "search"];

#[cfg(test)]
mod tests;

pub struct SettingsBackup {
    profile: Settings,
    includes_network: bool,
}

impl Settings {
    pub fn export_backup(&self, layout: WindowLayout, include_network: bool) -> io::Result<String> {
        let profile = project(self, include_network)?;
        profile.set_layout(layout);
        // Write the metadata last, so a truncated export is not mistaken for
        // a complete profile with some intentionally empty categories.
        profile.data.set_integer(HEADER, "version", VERSION);
        profile.data.set_boolean(HEADER, "network", include_network);
        let data = profile.data.to_data();
        check_size(data.len())?;
        Ok(data.to_string())
    }

    pub fn import_backup(&self, backup: &SettingsBackup, include_network: bool) -> io::Result<()> {
        self.import_backup_at(backup, include_network, &Self::path())
    }

    fn import_backup_at(
        &self,
        backup: &SettingsBackup,
        include_network: bool,
        path: &Path,
    ) -> io::Result<()> {
        let include_network = include_network && backup.includes_network;
        let profile = project(&backup.profile, include_network)?;
        let candidate = parse(self.data.to_data().as_str())?;
        replace_profile(&candidate, &profile.data, include_network);
        candidate.set_boolean("Session", "imported-layout", true);
        // Do not change any live setting until the complete candidate has
        // been committed to disk.
        Self::save_at(path, &candidate)?;
        replace_profile(&self.data, &profile.data, include_network);
        self.data.set_boolean("Session", "imported-layout", true);
        Ok(())
    }
}

impl SettingsBackup {
    pub fn write(path: &Path, data: &[u8]) -> io::Result<()> {
        Self::write_at(path, data, &Settings::path())
    }

    fn write_at(path: &Path, data: &[u8], settings_path: &Path) -> io::Result<()> {
        if EncryptedBackup::has_vault(data) {
            if data.len() >= encrypted::VAULT_LIMIT {
                return Err(invalid());
            }
        } else {
            check_file_size(data.len(), EncryptedBackup::is_encrypted(data))?;
        }
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("kdbx"))
        {
            return Err(invalid());
        }
        let parent = path.parent().ok_or_else(invalid)?.canonicalize()?;
        let name = path.file_name().ok_or_else(invalid)?;
        if settings_path.file_name() == Some(name)
            && settings_path
                .parent()
                .and_then(|directory| directory.canonicalize().ok())
                .as_ref()
                == Some(&parent)
        {
            return Err(io::Error::other(crate::tr!(
                "Выберите другой файл: нельзя заменить активный файл настроек резервной копией."
            )));
        }
        let path = parent.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() => {
                return Err(io::Error::other(crate::tr!(
                    "Выберите обычный файл для сохранения резервной копии."
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        write_private(&path, data)
    }

    pub fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
        let file = fs::File::from(rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other(crate::tr!(
                "Выберите обычный файл резервной копии."
            )));
        }
        let mut file = file;
        let mut bytes = Vec::new();
        (&mut file).take(64).read_to_end(&mut bytes)?;
        let vault = EncryptedBackup::has_vault(&bytes);
        let limit = if vault {
            encrypted::VAULT_LIMIT
        } else {
            encrypted::MAX_ENCRYPTED_BYTES
        };
        if meta.len() >= limit as u64 {
            return Err(invalid());
        }
        file.take(limit as u64).read_to_end(&mut bytes)?;
        if bytes.len() >= limit {
            return Err(invalid());
        }
        if !vault {
            check_file_size(bytes.len(), EncryptedBackup::is_encrypted(&bytes))?;
        }
        Ok(bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        check_size(bytes.len())?;
        let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
        let data = parse(text)?;
        if !data.has_group(HEADER) {
            return Err(io::Error::other(crate::tr!(
                "Выберите файл, созданный через «Экспорт настроек»."
            )));
        }
        let version = data.integer(HEADER, "version").map_err(|_| invalid())?;
        if version != VERSION {
            return Err(io::Error::other(crate::tr!(
                "Версия резервной копии не поддерживается."
            )));
        }
        let includes_network = data.boolean(HEADER, "network").map_err(|_| invalid())?;
        if !data.has_group("Options")
            || ["width", "height"]
                .iter()
                .any(|key| data.integer("Session", key).is_err())
        {
            return Err(invalid());
        }
        let profile = project(&Settings { data }, includes_network)?;
        Ok(Self {
            profile,
            includes_network,
        })
    }

    pub fn attach_vault(&self, path: &Path, keyfile: Option<&Path>) -> io::Result<()> {
        if !self.includes_network
            || super::valid_keepass_path(path.to_str().ok_or_else(invalid)?).is_none()
            || keyfile.is_some_and(|path| {
                path.to_str()
                    .and_then(super::valid_keepass_keyfile_path)
                    .is_none()
            })
        {
            return Err(invalid());
        }
        self.profile.set_keepass_database(Some(path));
        self.profile.set_keepass_keyfile(keyfile);
        self.profile.set_keepass_fallback(false);
        self.profile.set_keepass_enabled(true);
        Ok(())
    }

    pub fn includes_network(&self) -> bool {
        self.includes_network
    }

    pub fn password_scope(&self) -> super::PasswordScope {
        super::PasswordScope::new(&self.profile.network_favorites())
    }
}

fn check_size(len: usize) -> io::Result<()> {
    check_file_size(len, false)
}

fn check_file_size(len: usize, encrypted: bool) -> io::Result<()> {
    let limit = if encrypted {
        encrypted::MAX_ENCRYPTED_BYTES
    } else {
        MAX_SETTINGS_BYTES
    };
    if len >= limit {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            if encrypted {
                crate::tr!("Размер зашифрованной копии должен быть меньше 2 МиБ.")
            } else {
                crate::tr!("Размер копии настроек должен быть меньше 1 МиБ.")
            },
        ))
    } else {
        Ok(())
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        crate::tr!("Резервная копия повреждена или содержит недопустимые настройки."),
    )
}

fn parse(text: &str) -> io::Result<glib::KeyFile> {
    if text.contains('\0') {
        return Err(invalid());
    }
    let data = glib::KeyFile::new();
    data.load_from_data(text, glib::KeyFileFlags::NONE)
        .map_err(|_| invalid())?;
    Ok(data)
}

fn optional<T>(value: Result<T, glib::Error>) -> io::Result<Option<T>> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if error.matches(glib::KeyFileError::GroupNotFound)
                || error.matches(glib::KeyFileError::KeyNotFound) =>
        {
            Ok(None)
        }
        Err(_) => Err(invalid()),
    }
}

fn option_ids() -> impl Iterator<Item = OptionId> {
    // Automatic installation requires local consent on each device.
    options()
        .map(|&(id, ..)| id)
        .filter(|id| *id != OptionId::AutoInstall)
}

fn read_list(data: &glib::KeyFile, group: &str, limit: usize) -> io::Result<Vec<String>> {
    let mut items = Vec::new();
    for i in 0..limit {
        let Some(value) = optional(data.string(group, &i.to_string()))? else {
            break;
        };
        items.push(value.to_string());
    }
    Ok(items)
}

fn project(source: &Settings, network: bool) -> io::Result<Settings> {
    let profile = Settings {
        data: glib::KeyFile::new(),
    };
    let data = &source.data;
    for id in option_ids() {
        let value = optional(data.boolean("Options", id.key()))?;
        profile.set(id, value.unwrap_or_else(|| id.default_value()));
    }
    if let Some(theme) = optional(data.uint64("Options", "appearance"))? {
        if theme >= crate::theme::APPEARANCES.len() as u64 {
            return Err(invalid());
        }
        profile.set_appearance(theme as u32);
    }
    if let Some(family) = optional(data.string("Options", "font-family"))? {
        if family.is_empty() || family.chars().any(char::is_control) {
            return Err(invalid());
        }
        profile.set_font_family(Some(&family));
    }
    if let Some(color) = optional(data.string("Options", TEXT_COLOR_KEY))? {
        profile.set_text_color(Some(TextColor::parse(&color).ok_or_else(invalid)?));
    }
    if let Some(percent) = optional(data.integer("Options", WINDOW_TRANSPARENCY_KEY))? {
        profile.set_window_transparency(percent);
    }
    if let Some(width) = optional(data.integer("Options", RAIL_WIDTH_KEY))? {
        profile.set_rail_width(width);
    }
    for key in LAYOUT_KEYS
        .into_iter()
        .chain(["font-scale", "history-limit"])
    {
        if let Some(value) = optional(data.integer("Session", key))? {
            profile.set_number(key, value);
        }
    }
    for id in SHORTCUTS {
        if let Some(value) = optional(data.string("Shortcuts", id))? {
            profile.set_shortcut(id, &value);
        }
    }
    let pins = optional(data.string("Command palette", "pinned"))?;
    profile.set_pinned_commands(pins.as_deref());

    let favorites = read_list(data, "Favorites", 40)?
        .into_iter()
        .map(|value| match Folder::from_uri(&value) {
            Some(Folder::Local(path)) => Ok(path),
            _ => Err(invalid()),
        })
        .collect::<io::Result<Vec<_>>>()?;
    profile.set_favorites(favorites.iter().map(|path| path.as_path()));

    if network {
        if let Some(value) = optional(data.boolean("KeePass", "SecretServiceFallback"))? {
            profile.set_keepass_fallback(value);
        }
        let enabled = optional(data.boolean("KeePass", "enabled"))?;
        let database = optional(data.string("KeePass", "database"))?;
        if let Some(database) = database.as_ref() {
            if super::valid_keepass_path(database).is_none() {
                return Err(invalid());
            }
            profile.set_keepass_database(Some(Path::new(database)));
        }
        let keyfile = optional(data.string("KeePass", "keyfile"))?;
        if let Some(keyfile) = keyfile.as_ref() {
            if super::valid_keepass_keyfile_path(keyfile).is_none() {
                return Err(invalid());
            }
            profile.set_keepass_keyfile(Some(Path::new(keyfile)));
        }
        if enabled == Some(true) && database.is_none() {
            return Err(invalid());
        }
        if let Some(enabled) = enabled {
            profile.set_keepass_enabled(enabled);
        }
        let favorites = source.network_favorites();
        if data
            .groups()
            .iter()
            .filter(|group| group.starts_with(NETWORK_GROUP))
            .count()
            != favorites.len()
        {
            return Err(invalid());
        }
        profile.set_network_favorites(&favorites);
    }
    if let Some(raw) = optional(data.string("Workspaces", "sets-v1"))? {
        let mut sets = workspace::decode_backup(&raw).ok_or_else(invalid)?;
        if !network {
            keep_local_workspaces(&mut sets);
        }
        profile
            .data
            .set_string("Workspaces", "sets-v1", &workspace::encode(&sets));
    }
    for group in data.groups().iter() {
        if let Some(encoded) = group.strip_prefix("Search ") {
            let title = String::from_utf8(glib::base64_decode(encoded)).map_err(|_| invalid())?;
            if title.trim().is_empty()
                || title.chars().any(char::is_control)
                || glib::base64_encode(title.as_bytes()) != encoded
            {
                return Err(invalid());
            }
            profile.set_search(&title, Some(&read_list(data, group, SEARCH_VALUE_COUNT)?));
        }
    }
    Ok(profile)
}

fn keep_local_workspaces(sets: &mut Vec<Workspace>) {
    let local = |tab: &Folder| matches!(tab, Folder::Local(_));
    sets.retain_mut(|set| {
        set.panes.iter_mut().all(|pane| {
            let selected = pane.tabs[..pane.selected]
                .iter()
                .filter(|tab| local(tab))
                .count();
            pane.tabs.retain(local);
            if pane.tabs.is_empty() {
                return false;
            }
            pane.selected = selected.min(pane.tabs.len() - 1);
            true
        })
    });
}

fn replace_profile(target: &glib::KeyFile, source: &glib::KeyFile, network: bool) {
    for key in option_ids().map(OptionId::key).chain([
        "appearance",
        "font-family",
        TEXT_COLOR_KEY,
        WINDOW_TRANSPARENCY_KEY,
        RAIL_WIDTH_KEY,
    ]) {
        let _ = target.remove_key("Options", key);
    }
    for key in LAYOUT_KEYS
        .into_iter()
        .chain(["font-scale", "history-limit"])
    {
        let _ = target.remove_key("Session", key);
    }
    for key in SHORTCUTS {
        let _ = target.remove_key("Shortcuts", key);
    }
    for (group, key) in [("Command palette", "pinned"), ("Workspaces", "sets-v1")] {
        let _ = target.remove_key(group, key);
    }
    if network {
        let _ = target.remove_group("KeePass");
    }
    for group in target.groups().iter() {
        if group == "Favorites"
            || group.starts_with("Search ")
            || network && (group.starts_with(NETWORK_GROUP) || group == "KeePass")
        {
            let _ = target.remove_group(group);
        }
    }
    for group in source.groups().iter() {
        if let Ok(keys) = source.keys(group) {
            for key in keys.iter() {
                if let Ok(value) = source.value(group, key) {
                    target.set_value(group, key, &value);
                }
            }
        }
    }
}
