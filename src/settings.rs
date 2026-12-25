use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crate::locations::{Location, RemoteUri};
use gtk::{gio, glib};

mod backup;
pub(crate) mod network_keepass;
mod network_passwords;
pub use backup::{EncryptedBackup, SettingsBackup};
pub use network_passwords::{
    NetworkCredential, PasswordScope, SavedPassword, lookup_system_password, restore_passwords,
    store_system_password,
};

#[derive(Clone, PartialEq, Eq)]
pub struct NetworkResource {
    pub name: String,
    pub uri: RemoteUri,
}

pub struct NetworkFavorite {
    pub name: String,
    pub root: RemoteUri,
    pub last: RemoteUri,
    pub pinned: bool,
    pub suppressed: bool,
    pub resources: Vec<NetworkResource>,
    pub dismissed_resources: Vec<RemoteUri>,
}

pub const VIEW: &str = "Вид окна";
pub const BEHAVIOR: &str = "Основные функции";
pub(crate) const SEARCH_VALUE_COUNT: usize = 26;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OptionId {
    Toolbar,
    Rail,
    Drives,
    DualDrives,
    FlatDrives,
    DriveMenu,
    Tabs,
    PathBar,
    Breadcrumbs,
    HoverCrumbs,
    History,
    Columns,
    ParentRow,
    Status,
    Command,
    CommandFocus,
    FunctionKeys,
    Flat,
    SystemBackground,
    Thumbnails,
    Unique,
    CheckUpdates,
    AutoInstall,
    RootMount,
    SingleClick,
    RenameStem,
    CompletePaths,
    CompleteNames,
    FilesOnly,
    RightSelection,
    IconSelection,
    TouchIcons,
    SpaceSize,
    ActionSize,
    VerifyCopy,
    KeepDirectories,
    KeepLayout,
    KeepCommands,
    KeepHistory,
}

use OptionId::*;
pub(crate) type Item = (OptionId, &'static str, bool, Option<OptionId>);

pub const WORK_AREA_OPTIONS: &[Item] = &[(
    ParentRow,
    "Показывать «На уровень выше» (..) в списке файлов",
    false,
    None,
)];

pub const VIEW_OPTIONS: &[(&str, &[Item])] = &[
    (
        "Компоненты окна",
        &[
            (Toolbar, "Главная панель инструментов", true, None),
            (Rail, "Центральная панель инструментов", true, None),
            (Drives, "Кнопки дисков", false, None),
            (DualDrives, "Две панели кнопок дисков", false, Some(Drives)),
            (FlatDrives, "Плоские кнопки дисков", true, Some(Drives)),
            (DriveMenu, "Выпадающий список дисков", false, None),
            (Tabs, "Меню вкладок в заголовках панелей", false, None),
            (
                PathBar,
                "Заголовок файловой панели с текущим путём",
                true,
                None,
            ),
            (Breadcrumbs, "Цепочки навигации", false, Some(PathBar)),
            (
                HoverCrumbs,
                "Раскрывать цепочку при наведении",
                false,
                Some(Breadcrumbs),
            ),
            (
                History,
                "Кнопки истории и избранных каталогов",
                false,
                Some(PathBar),
            ),
            (Columns, "Заголовки колонок", true, None),
            (Status, "Строка состояния", true, None),
            (Command, "Командная строка", false, None),
            (
                CommandFocus,
                "Выполнять команду только при фокусе в строке",
                true,
                Some(Command),
            ),
            (FunctionKeys, "Панель функциональных клавиш", true, None),
        ],
    ),
    (
        "Оформление",
        &[
            (Flat, "Плоский интерфейс файловых панелей", false, None),
            (
                SystemBackground,
                "Системный фон главного меню и панелей инструментов",
                false,
                None,
            ),
            (Thumbnails, "Миниатюры изображений", true, None),
        ],
    ),
];

pub const BEHAVIOR_OPTIONS: &[(&str, &[Item])] = &[
    (
        "Поведение программы",
        &[
            (
                Unique,
                "Только один экземпляр приложения (после перезапуска)",
                true,
                None,
            ),
            (
                CheckUpdates,
                "Проверять обновления при запуске",
                false,
                None,
            ),
            (
                AutoInstall,
                "Загружать и устанавливать автоматически",
                false,
                Some(CheckUpdates),
            ),
            (
                RootMount,
                "При смене диска открывать его корневую папку",
                true,
                None,
            ),
            (
                SingleClick,
                "Открывать файлы и папки одним щелчком",
                false,
                None,
            ),
            (
                RenameStem,
                "При переименовании выделять имя без расширения",
                false,
                None,
            ),
            (
                CompletePaths,
                "Автозавершение путей в адресной строке",
                false,
                None,
            ),
            (
                CompleteNames,
                "Подсказывать также имена файлов",
                false,
                Some(CompletePaths),
            ),
        ],
    ),
    (
        "Выделение с клавиатуры",
        &[(
            FilesOnly,
            "По Num+ / Num* выделять только файлы",
            false,
            None,
        )],
    ),
    (
        "Выделение мышью",
        &[
            (
                RightSelection,
                "Выделять правой кнопкой, удерживать для меню",
                false,
                None,
            ),
            (
                IconSelection,
                "Переключать выделение щелчком по значку",
                false,
                None,
            ),
            (
                TouchIcons,
                "Щелчок по значку только на сенсорном экране",
                false,
                Some(IconSelection),
            ),
        ],
    ),
    (
        "Размер каталогов и копирование",
        &[
            (
                VerifyCopy,
                "Сверять локальные копии с оригиналом побайтово",
                false,
                None,
            ),
            (SpaceSize, "Считать размер по пробелу", false, None),
            (
                ActionSize,
                "Показывать размер перед копированием и удалением",
                false,
                None,
            ),
        ],
    ),
    (
        "Сохранять при выходе",
        &[
            (KeepDirectories, "Текущие каталоги панелей", false, None),
            (
                KeepLayout,
                "Размер окна, положение разделителя и вид панелей",
                false,
                None,
            ),
            (KeepCommands, "Историю командной строки", false, None),
            (KeepHistory, "Историю каталогов", false, None),
        ],
    ),
];

fn options() -> impl Iterator<Item = &'static Item> {
    WORK_AREA_OPTIONS.iter().chain(
        VIEW_OPTIONS
            .iter()
            .chain(BEHAVIOR_OPTIONS)
            .flat_map(|(_, items)| *items),
    )
}

impl OptionId {
    fn key(self) -> &'static str {
        match self {
            Toolbar => "toolbar",
            Rail => "rail",
            Drives => "drives",
            DualDrives => "dual-drives",
            FlatDrives => "flat-drives",
            DriveMenu => "drive-menu",
            Tabs => "tabs",
            PathBar => "path-bar",
            Breadcrumbs => "breadcrumbs",
            HoverCrumbs => "hover-crumbs",
            History => "history-buttons",
            Columns => "columns",
            ParentRow => "parent-row",
            Status => "status",
            Command => "command-line",
            CommandFocus => "command-focus",
            FunctionKeys => "function-keys",
            Flat => "flat",
            SystemBackground => "system-background",
            Thumbnails => "thumbnails",
            Unique => "unique",
            AutoInstall => "auto-install-updates",
            CheckUpdates => "check-updates",
            RootMount => "root-mount",
            SingleClick => "single-click",
            RenameStem => "rename-stem",
            CompletePaths => "complete-paths",
            CompleteNames => "complete-names",
            FilesOnly => "select-files-only",
            RightSelection => "right-selection",
            IconSelection => "icon-selection",
            TouchIcons => "touch-icons",
            SpaceSize => "space-size",
            VerifyCopy => "verify-copy",
            ActionSize => "action-size",
            KeepDirectories => "remember-directories",
            KeepLayout => "remember-layout",
            KeepCommands => "remember-commands",
            KeepHistory => "remember-history",
        }
    }

    fn default_value(self) -> bool {
        options()
            .find_map(|&(id, _, value, _)| (id == self).then_some(value))
            .unwrap_or(false)
    }
}

#[derive(Clone)]
pub struct Settings {
    data: glib::KeyFile,
}

const MAX_SETTINGS_BYTES: usize = 1024 * 1024;
const TEXT_COLOR_KEY: &str = "text-color";
const WINDOW_TRANSPARENCY_KEY: &str = "window-transparency";
const RAIL_WIDTH_KEY: &str = "rail-width";
const KEEPASS_ENABLED_KEY: &str = "enabled";
const KEEPASS_DATABASE_KEY: &str = "database";
const KEEPASS_KEYFILE_KEY: &str = "keyfile";
const KEEPASS_GROUP: &str = "KeePass";
pub const MAX_WINDOW_TRANSPARENCY: i32 = 90;
pub const MIN_RAIL_WIDTH: i32 = 36;
pub const MAX_RAIL_WIDTH: i32 = 120;
pub const DEFAULT_RAIL_WIDTH: i32 = 44;
const LAYOUT_KEYS: [&str; 6] = [
    "width",
    "height",
    "divider",
    "maximized",
    "compact-0",
    "compact-1",
];

pub struct WindowLayout {
    pub width: i32,
    pub height: i32,
    pub divider: Option<i32>,
    pub maximized: bool,
    pub compact: [bool; 2],
}

impl Settings {
    fn path() -> PathBuf {
        glib::user_config_dir().join("ar4yCommander/settings.ini")
    }

    pub fn load() -> Self {
        let data = glib::KeyFile::new();
        let path = Self::path();
        if std::fs::metadata(&path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() < MAX_SETTINGS_BYTES as u64)
        {
            let _ = data.load_from_file(path, glib::KeyFileFlags::NONE);
        }
        Self { data }
    }

    pub fn get(&self, id: OptionId) -> bool {
        self.data
            .boolean("Options", id.key())
            .unwrap_or_else(|_| id.default_value())
    }

    pub fn set(&self, id: OptionId, value: bool) {
        self.data.set_boolean("Options", id.key(), value);
    }

    pub fn reset_preferences(&self) {
        let _ = self.data.remove_group("Options");
        let _ = self.data.remove_group("Session");
        let _ = self.data.remove_group("Shortcuts");
        let _ = self.data.remove_key("Interface", "language");
    }

    pub fn explicit_language(&self) -> Option<String> {
        self.data
            .string("Interface", "language")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    pub fn set_language(&self, language: &str) {
        self.data.set_string("Interface", "language", language);
    }

    pub fn keepass_fallback(&self) -> bool {
        self.data
            .boolean(KEEPASS_GROUP, "SecretServiceFallback")
            .unwrap_or(true)
    }
    pub fn set_keepass_fallback(&self, allowed: bool) {
        self.data
            .set_boolean(KEEPASS_GROUP, "SecretServiceFallback", allowed);
    }

    pub fn password_store_chosen(&self) -> bool {
        self.data
            .has_key(KEEPASS_GROUP, KEEPASS_ENABLED_KEY)
            .unwrap_or(false)
    }

    pub fn keepass_enabled(&self) -> bool {
        self.data
            .boolean(KEEPASS_GROUP, KEEPASS_ENABLED_KEY)
            .unwrap_or(false)
    }

    pub fn set_keepass_enabled(&self, enabled: bool) {
        self.data
            .set_boolean(KEEPASS_GROUP, KEEPASS_ENABLED_KEY, enabled);
    }

    pub fn keepass_database(&self) -> Option<PathBuf> {
        self.data
            .string(KEEPASS_GROUP, KEEPASS_DATABASE_KEY)
            .ok()
            .and_then(|value| valid_keepass_path(&value))
    }

    pub fn set_keepass_database(&self, path: Option<&Path>) {
        if let Some(path) = path
            .and_then(Path::to_str)
            .filter(|path| valid_keepass_path(path).is_some())
        {
            self.data
                .set_string(KEEPASS_GROUP, KEEPASS_DATABASE_KEY, path);
        } else {
            let _ = self.data.remove_key(KEEPASS_GROUP, KEEPASS_DATABASE_KEY);
        }
    }

    pub fn keepass_keyfile(&self) -> Option<PathBuf> {
        self.data
            .string(KEEPASS_GROUP, KEEPASS_KEYFILE_KEY)
            .ok()
            .and_then(|value| valid_keepass_keyfile_path(&value))
    }

    pub fn set_keepass_keyfile(&self, path: Option<&Path>) {
        if let Some(path) = path
            .and_then(Path::to_str)
            .filter(|path| valid_keepass_keyfile_path(path).is_some())
        {
            self.data
                .set_string(KEEPASS_GROUP, KEEPASS_KEYFILE_KEY, path);
        } else {
            let _ = self.data.remove_key(KEEPASS_GROUP, KEEPASS_KEYFILE_KEY);
        }
    }

    pub fn shortcut(&self, id: &str) -> Option<glib::GString> {
        self.data.string("Shortcuts", id).ok()
    }

    pub fn set_shortcut(&self, id: &str, value: &str) {
        self.data.set_string("Shortcuts", id, value);
    }

    pub fn pinned_commands(&self) -> Option<glib::GString> {
        self.data.string("Command palette", "pinned").ok()
    }

    pub fn set_pinned_commands(&self, value: Option<&str>) {
        if let Some(value) = value {
            self.data.set_string("Command palette", "pinned", value);
        } else {
            let _ = self.data.remove_group("Command palette");
        }
    }

    pub fn workspaces(&self) -> Vec<crate::workspace::Workspace> {
        self.data
            .string("Workspaces", "sets-v1")
            .ok()
            .map_or_else(Vec::new, |value| crate::workspace::decode(&value))
    }

    pub fn save_workspaces(&self, sets: &[crate::workspace::Workspace]) -> io::Result<()> {
        let group = "Workspaces";
        let key = "sets-v1";
        let previous = self.data.string(group, key).ok();
        self.data
            .set_string(group, key, &crate::workspace::encode(sets));
        if let Err(error) = self.save() {
            if let Some(previous) = previous {
                self.data.set_string(group, key, &previous);
            } else {
                let _ = self.data.remove_key(group, key);
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn directory(&self, side: usize) -> Option<PathBuf> {
        let uri = self
            .data
            .string("Session", if side == 0 { "left" } else { "right" })
            .ok()?;
        let path = gio::prelude::FileExt::path(&gio::File::for_uri(&uri))?;
        path.is_dir().then_some(path)
    }

    pub fn set_directory(&self, side: usize, path: Option<&std::path::Path>) {
        use gio::prelude::FileExt;
        let key = if side == 0 { "left" } else { "right" };
        if let Some(path) = path {
            self.data
                .set_string("Session", key, &gio::File::for_path(path).uri());
        } else {
            let _ = self.data.remove_key("Session", key);
        }
    }

    pub fn number(&self, key: &str) -> Option<i32> {
        self.data.integer("Session", key).ok()
    }

    pub fn font_family(&self) -> Option<glib::GString> {
        self.data.string("Options", "font-family").ok()
    }

    pub fn set_font_family(&self, family: Option<&str>) {
        if let Some(family) = family {
            self.data.set_string("Options", "font-family", family);
        } else {
            let _ = self.data.remove_key("Options", "font-family");
        }
    }

    pub fn text_color(&self) -> Option<crate::theme::TextColor> {
        crate::theme::TextColor::parse(&self.data.string("Options", TEXT_COLOR_KEY).ok()?)
    }

    pub fn set_text_color(&self, color: Option<crate::theme::TextColor>) {
        if let Some(color) = color {
            self.data
                .set_string("Options", TEXT_COLOR_KEY, &color.to_string());
        } else {
            let _ = self.data.remove_key("Options", TEXT_COLOR_KEY);
        }
    }

    pub fn appearance(&self) -> u32 {
        self.data
            .uint64("Options", "appearance")
            .ok()
            .filter(|value| *value < crate::theme::APPEARANCES.len() as u64)
            .unwrap_or(0) as u32
    }

    pub fn set_appearance(&self, appearance: u32) {
        self.data
            .set_uint64("Options", "appearance", appearance.into());
    }

    pub fn window_transparency(&self) -> i32 {
        self.data
            .integer("Options", WINDOW_TRANSPARENCY_KEY)
            .unwrap_or(0)
            .clamp(0, MAX_WINDOW_TRANSPARENCY)
    }

    pub fn set_window_transparency(&self, percent: i32) {
        self.data.set_integer(
            "Options",
            WINDOW_TRANSPARENCY_KEY,
            percent.clamp(0, MAX_WINDOW_TRANSPARENCY),
        );
    }

    pub fn rail_width(&self) -> i32 {
        self.data
            .integer("Options", RAIL_WIDTH_KEY)
            .unwrap_or(DEFAULT_RAIL_WIDTH)
            .clamp(MIN_RAIL_WIDTH, MAX_RAIL_WIDTH)
    }

    pub fn set_rail_width(&self, width: i32) {
        self.data.set_integer(
            "Options",
            RAIL_WIDTH_KEY,
            width.clamp(MIN_RAIL_WIDTH, MAX_RAIL_WIDTH),
        );
    }

    pub fn set_number(&self, key: &str, value: i32) {
        self.data.set_integer("Session", key, value);
    }

    pub fn layout(&self) -> WindowLayout {
        let width = self.number("width").unwrap_or(1120).clamp(680, 4096);
        WindowLayout {
            width,
            height: self.number("height").unwrap_or(680).clamp(340, 2160),
            divider: self
                .number("divider")
                .map(|position| position.clamp(120, width - 120)),
            maximized: self.number("maximized") == Some(1),
            compact: ["compact-0", "compact-1"].map(|key| self.number(key) == Some(1)),
        }
    }

    pub fn has_imported_layout(&self) -> bool {
        self.data.boolean("Session", "imported-layout") == Ok(true)
    }

    pub fn set_layout(&self, layout: WindowLayout) {
        for (key, value) in LAYOUT_KEYS.into_iter().zip([
            Some(layout.width),
            Some(layout.height),
            layout.divider,
            Some(i32::from(layout.maximized)),
            Some(i32::from(layout.compact[0])),
            Some(i32::from(layout.compact[1])),
        ]) {
            if let Some(value) = value {
                self.set_number(key, value);
            } else {
                let _ = self.data.remove_key("Session", key);
            }
        }
    }

    pub fn commands(&self) -> Vec<String> {
        (0..40)
            .map_while(|index| self.data.string("Commands", &index.to_string()).ok())
            .map(|text| text.to_string())
            .collect()
    }

    pub fn set_commands(&self, commands: &[String]) {
        let _ = self.data.remove_group("Commands");
        for (index, command) in commands.iter().take(40).enumerate() {
            self.data
                .set_string("Commands", &index.to_string(), command);
        }
    }

    pub fn history_limit(&self) -> usize {
        self.number("history-limit").unwrap_or(20).clamp(1, 100) as usize
    }

    pub fn directory_history(&self, side: usize) -> impl Iterator<Item = PathBuf> + '_ {
        let group = if side == 0 {
            "Left history"
        } else {
            "Right history"
        };
        self.path_list(group, self.history_limit())
    }

    pub fn set_directory_history<'a>(
        &self,
        side: usize,
        paths: impl IntoIterator<Item = &'a std::path::Path>,
    ) {
        let group = if side == 0 {
            "Left history"
        } else {
            "Right history"
        };
        self.set_path_list(group, self.history_limit(), paths);
    }

    pub fn favorites(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.path_list("Favorites", 40)
    }

    pub fn network_favorites(&self) -> Vec<NetworkFavorite> {
        (0..40)
            .filter_map(|index| {
                let group = format!("Network favorite {index}");
                let name = self.data.string(&group, "name").ok()?.to_string();
                let root = RemoteUri::parse(&self.data.string(&group, "root").ok()?)?;
                if name.trim().is_empty()
                    || !Location::Remote(root.clone()).is_bookmarkable_remote()
                {
                    return None;
                }
                use gio::prelude::FileExt;
                let last = self
                    .data
                    .string(&group, "last")
                    .ok()
                    .and_then(|value| RemoteUri::parse(&value))
                    .filter(|uri| uri == &root || uri.file().has_prefix(&root.file()))
                    .unwrap_or_else(|| root.clone());
                let pinned = self.data.boolean(&group, "pinned").unwrap_or(false);
                let suppressed = self.data.boolean(&group, "suppressed").unwrap_or(false);
                let resource_count = self
                    .data
                    .integer(&group, "resources")
                    .ok()
                    .unwrap_or(0)
                    .clamp(0, 64) as usize;
                let resources = (0..resource_count)
                    .filter_map(|index| {
                        let name = self
                            .data
                            .string(&group, &format!("resource-{index}-name"))
                            .ok()?
                            .trim()
                            .to_owned();
                        let uri = self
                            .data
                            .string(&group, &format!("resource-{index}-uri"))
                            .ok()
                            .and_then(|value| RemoteUri::parse(&value))?;
                        (!name.is_empty()).then_some(NetworkResource { name, uri })
                    })
                    .collect();
                let dismissed_count = self
                    .data
                    .integer(&group, "dismissed-count")
                    .ok()
                    .unwrap_or(0)
                    .clamp(0, 64) as usize;
                let dismissed_resources = (0..dismissed_count)
                    .filter_map(|index| {
                        self.data
                            .string(&group, &format!("dismissed-{index}"))
                            .ok()
                            .and_then(|value| RemoteUri::parse(&value))
                    })
                    .collect();
                Some(NetworkFavorite {
                    name,
                    root,
                    last,
                    pinned,
                    suppressed,
                    resources,
                    dismissed_resources,
                })
            })
            .collect()
    }

    pub fn set_network_favorites(&self, favorites: &[NetworkFavorite]) {
        for index in 0..40 {
            let group = format!("Network favorite {index}");
            if let Some(item) = favorites.get(index) {
                // Drop old indexed keys first: counts alone do not erase stale
                // resource/dismissed entries when a favorite shrinks.
                let _ = self.data.remove_group(&group);
                self.data.set_string(&group, "name", &item.name);
                self.data.set_string(&group, "root", item.root.as_str());
                self.data.set_string(&group, "last", item.last.as_str());
                self.data.set_boolean(&group, "pinned", item.pinned);
                self.data.set_boolean(&group, "suppressed", item.suppressed);
                self.data
                    .set_integer(&group, "resources", item.resources.len() as i32);
                for (index, resource) in item.resources.iter().take(64).enumerate() {
                    self.data
                        .set_string(&group, &format!("resource-{index}-name"), &resource.name);
                    self.data.set_string(
                        &group,
                        &format!("resource-{index}-uri"),
                        resource.uri.as_str(),
                    );
                }
                self.data.set_integer(
                    &group,
                    "dismissed-count",
                    item.dismissed_resources.len() as i32,
                );
                for (index, uri) in item.dismissed_resources.iter().take(64).enumerate() {
                    self.data
                        .set_string(&group, &format!("dismissed-{index}"), uri.as_str());
                }
            } else {
                let _ = self.data.remove_group(&group);
            }
        }
    }

    pub fn wdx_plugins(&self) -> Vec<String> {
        (0..32)
            .filter_map(|index| self.data.string("WDX", &index.to_string()).ok())
            .map(|value| value.to_string())
            .collect()
    }

    pub fn set_wdx_plugins(&self, paths: &[String]) {
        let _ = self.data.remove_group("WDX");
        for (index, path) in paths.iter().take(32).enumerate() {
            self.data.set_string("WDX", &index.to_string(), path);
        }
    }

    pub fn plugin_sources(&self) -> Vec<String> {
        let mut sources = Vec::new();
        for index in 0..crate::plugins::MAX_SOURCES {
            let Ok(value) = self.data.string("Plugin sources", &index.to_string()) else {
                continue;
            };
            let value = value.trim();
            if crate::plugins::valid_source_url(value).is_ok()
                && !sources.iter().any(|source| source == value)
            {
                sources.push(value.to_owned());
            }
        }
        sources
    }

    pub fn set_plugin_sources(&self, sources: &[String]) {
        let _ = self.data.remove_group("Plugin sources");
        let mut saved = Vec::new();
        for source in sources {
            let source = source.trim();
            if saved.len() >= crate::plugins::MAX_SOURCES {
                break;
            }
            if crate::plugins::valid_source_url(source).is_ok()
                && !saved.iter().any(|item| item == source)
            {
                saved.push(source.to_owned());
                self.data
                    .set_string("Plugin sources", &(saved.len() - 1).to_string(), source);
            }
        }
    }

    pub fn set_favorites<'a>(&self, paths: impl IntoIterator<Item = &'a std::path::Path>) {
        self.set_path_list("Favorites", 40, paths);
    }

    pub fn tabs(&self, side: usize) -> impl Iterator<Item = PathBuf> + '_ {
        self.path_list(
            if side == 0 { "Left tabs" } else { "Right tabs" },
            crate::workspace::MAX_TABS,
        )
    }

    pub fn set_tabs<'a>(&self, side: usize, paths: impl IntoIterator<Item = &'a std::path::Path>) {
        self.set_path_list(
            if side == 0 { "Left tabs" } else { "Right tabs" },
            crate::workspace::MAX_TABS,
            paths,
        );
    }

    fn path_list(&self, group: &'static str, limit: usize) -> impl Iterator<Item = PathBuf> + '_ {
        (0..limit).map_while(move |index| {
            let uri = self.data.string(group, &index.to_string()).ok()?;
            gio::prelude::FileExt::path(&gio::File::for_uri(&uri))
        })
    }

    fn set_path_list<'a>(
        &self,
        group: &str,
        limit: usize,
        paths: impl IntoIterator<Item = &'a std::path::Path>,
    ) {
        use gio::prelude::FileExt;
        let _ = self.data.remove_group(group);
        for (index, path) in paths.into_iter().take(limit).enumerate() {
            self.data
                .set_string(group, &index.to_string(), &gio::File::for_path(path).uri());
        }
    }

    pub fn search_names(&self) -> Vec<String> {
        self.data
            .groups()
            .iter()
            .filter_map(|group| {
                group
                    .strip_prefix("Search ")
                    .and_then(|id| String::from_utf8(glib::base64_decode(id)).ok())
            })
            .collect()
    }

    pub fn search_values(&self, title: &str) -> Vec<String> {
        let group = format!("Search {}", glib::base64_encode(title.as_bytes()));
        (0..SEARCH_VALUE_COUNT)
            .map_while(|index| self.data.string(&group, &index.to_string()).ok())
            .map(|value| value.to_string())
            .collect()
    }

    pub fn set_search(&self, title: &str, values: Option<&[String]>) {
        let group = format!("Search {}", glib::base64_encode(title.as_bytes()));
        let _ = self.data.remove_group(&group);
        if let Some(values) = values {
            for (index, value) in values.iter().take(SEARCH_VALUE_COUNT).enumerate() {
                self.data.set_string(&group, &index.to_string(), value);
            }
        }
    }

    pub fn save(&self) -> io::Result<()> {
        Self::save_at(&Self::path(), &self.data)
    }

    #[cfg(test)]
    pub(crate) fn from_serialized(text: &str) -> Self {
        let data = glib::KeyFile::new();
        data.load_from_data(text, glib::KeyFileFlags::NONE)
            .expect("test settings data");
        Self { data }
    }

    #[cfg(test)]
    pub(crate) fn serialized(&self) -> String {
        self.data.to_data().to_string()
    }

    #[cfg(test)]
    pub(crate) fn has_key(&self, group: &str, key: &str) -> bool {
        self.data.has_key(group, key).unwrap_or(false)
    }

    fn save_at(path: &Path, data: &glib::KeyFile) -> io::Result<()> {
        let data = data.to_data();
        if data.len() >= MAX_SETTINGS_BYTES {
            return Err(io::Error::other(crate::tr!(
                "Размер настроек превышает допустимый."
            )));
        }
        let parent = path.parent().expect("settings directory");
        fs::create_dir_all(parent)?;
        write_private(path, data.as_bytes())
    }
}

pub(crate) fn valid_keepass_keyfile_path(value: &str) -> Option<PathBuf> {
    let path = Path::new(value);
    (value.len() <= 4096
        && !value.chars().any(char::is_control)
        && path.is_absolute()
        && path.file_name().is_some())
    .then(|| path.to_path_buf())
}

pub(crate) fn valid_keepass_path(value: &str) -> Option<PathBuf> {
    let path = Path::new(value);
    (value.len() <= 4096
        && !value.chars().any(char::is_control)
        && path.is_absolute()
        && path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("kdbx")))
    .then(|| path.to_path_buf())
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let parent = path.parent().expect("settings directory");
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}
