use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use ed25519_dalek::{Signature, VerifyingKey};
use gtk::glib;
use rustix::fs::{FlockOperation, OFlags, flock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::files::FileIdentity;

const MAX_CATALOG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PACKAGE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PLUGIN_EXPANDED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SCAN_FILES: usize = 4096;
const MAX_PLUGIN_DEPTH: usize = 8;
const WDX_EXTENSIONS: [&str; 3] = ["wdx", "so", "lua"];
const WCX_EXTENSIONS: [&str; 2] = ["wcx", "so"];
const WLX_EXTENSIONS: [&str; 3] = ["wlx", "wlx64", "so"];
const WFX_EXTENSIONS: [&str; 3] = ["wfx", "wfx64", "so"];
const PLUGIN_EXTENSIONS: [&str; 8] = ["wdx", "wcx", "wlx", "wlx64", "wfx", "wfx64", "so", "lua"];
pub const MAX_SOURCES: usize = 16;
pub const MAX_TRUSTED_PUBLIC_KEYS: usize = 32;

const MAX_DEPENDENCIES: usize = 32;
const REGISTRY_FILE: &str = ".registry.json";
const REGISTRY_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PluginType {
    #[default]
    Wdx,
    Wcx,
    Wlx,
    Wfx,
}

impl PluginType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wdx => "wdx",
            Self::Wcx => "wcx",
            Self::Wlx => "wlx",
            Self::Wfx => "wfx",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("wdx") {
            Some(Self::Wdx)
        } else if value.eq_ignore_ascii_case("wcx") {
            Some(Self::Wcx)
        } else if value.eq_ignore_ascii_case("wlx") {
            Some(Self::Wlx)
        } else if value.eq_ignore_ascii_case("wfx") {
            Some(Self::Wfx)
        } else {
            None
        }
    }

    fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Wdx => &WDX_EXTENSIONS,
            Self::Wcx => &WCX_EXTENSIONS,
            Self::Wlx => &WLX_EXTENSIONS,
            Self::Wfx => &WFX_EXTENSIONS,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSource {
    pub url: String,
    pub enabled: bool,
}

impl PluginSource {
    pub fn new(url: impl Into<String>, enabled: bool) -> Self {
        Self {
            url: url.into(),
            enabled,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        valid_source_url(&self.url)
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Plugin {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub version: String,
    #[serde(rename = "type")]
    pub plugin_type: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub archive: Option<bool>,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub signing_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CatalogFile {
    Envelope { plugins: Vec<Plugin> },
    List(Vec<Plugin>),
}

impl Plugin {
    pub fn kind(&self) -> Option<PluginType> {
        PluginType::parse(&self.plugin_type)
    }

    fn is_archive(&self) -> bool {
        self.archive.unwrap_or_else(|| {
            let path = self.url.split(['?', '#']).next().unwrap_or(&self.url);
            let lower = path.to_ascii_lowercase();
            [
                ".zip", ".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tar.xz", ".txz",
                ".tar.zst", ".tzst", ".7z", ".rar",
            ]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        let Some(kind) = self.kind() else {
            return Err(crate::trf!(
                "Плагин «{}» имеет неподдерживаемый тип «{}». Поддерживаются WDX, WCX, WLX и WFX.",
                self.name,
                self.plugin_type
            ));
        };
        if !valid_id(&self.id) {
            return Err(crate::tr!(
                "Идентификатор плагина должен состоять из латинских букв, цифр, точек, дефиса и подчёркивания."
            )
            .into());
        }
        if !valid_text(&self.name, 1, 160)
            || !valid_text(&self.version, 1, 64)
            || !valid_text(&self.description, 0, 2000)
        {
            return Err(
                crate::tr!("Каталог содержит пустое или некорректное описание плагина.").into(),
            );
        }
        valid_source_url(&self.url)?;
        if self.sha256.len() != 64 || !self.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(
                crate::tr!("В каталоге указана некорректная контрольная сумма SHA-256.").into(),
            );
        }
        match (&self.signature, &self.signing_key) {
            (None, None) => {}
            (Some(signature), Some(signing_key))
                if normalize_ed25519_signature(signature).is_some()
                    && normalize_ed25519_public_key(signing_key).is_some() => {}
            (Some(_), Some(_)) => {
                return Err(crate::tr!(
                    "Подпись Ed25519 или публичный ключ плагина имеют неверный формат."
                )
                .into());
            }
            _ => {
                return Err(
                    crate::tr!("Поля signature и signing_key должны быть указаны вместе.").into(),
                );
            }
        }
        if let Some(entry) = &self.entry {
            if sanitize_relative(entry).is_none() {
                return Err(crate::tr!("Плагин содержит недопустимый путь внутри архива.").into());
            }
            if !has_plugin_extension_for(Path::new(entry), kind) {
                return Err(crate::trf!(
                    "Файл плагина «{}» не соответствует типу {}.",
                    entry,
                    kind.as_str().to_ascii_uppercase()
                ));
            }
        }
        if self.dependencies.len() > MAX_DEPENDENCIES
            || self
                .dependencies
                .iter()
                .any(|dependency| !valid_id(dependency) || dependency == &self.id)
            || self
                .dependencies
                .iter()
                .enumerate()
                .any(|(index, value)| self.dependencies[..index].contains(value))
        {
            return Err(crate::tr!(
                "Список зависимостей плагина содержит недопустимый или повторяющийся идентификатор."
            )
            .into());
        }
        if !self.is_archive()
            && self
                .entry
                .as_deref()
                .is_some_and(|entry| !single_name(entry))
        {
            return Err(crate::tr!("Для одиночного файла плагина укажите только его имя.").into());
        }
        Ok(())
    }

    fn download_name(&self) -> Result<String, String> {
        let kind = self
            .kind()
            .ok_or_else(|| crate::tr!("Плагин имеет неподдерживаемый тип.").to_owned())?;
        if let Some(entry) = &self.entry {
            if single_name(entry) && has_plugin_extension_for(Path::new(entry), kind) {
                return Ok(entry.to_owned());
            }
        }
        let path = self.url.split(['?', '#']).next().unwrap_or(&self.url);
        let name = Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| single_name(name) && has_plugin_extension_for(Path::new(name), kind))
            .ok_or_else(|| {
                crate::tr!(
                    "Не удалось определить имя файла плагина. Укажите поле entry в каталоге."
                )
                .to_owned()
            })?;
        Ok(name.to_owned())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct BackupVersion {
    pub version: String,
    pub sha256: String,
    pub entry: String,
    pub directory: String,
    pub installed_at: u64,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub plugin_type: PluginType,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct InstalledPlugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub source: String,
    pub sha256: String,
    pub entry: String,
    #[serde(default)]
    pub plugin_type: PluginType,
    #[serde(default)]
    pub dependencies: Vec<String>,
    pub enabled: bool,
    pub installed_at: u64,
    #[serde(default)]
    pub previous: Option<BackupVersion>,
}

#[derive(Debug, Deserialize, Serialize)]
struct PluginRegistry {
    version: u32,
    #[serde(default)]
    plugins: Vec<InstalledPlugin>,
}

impl Default for PluginRegistry {
    fn default() -> Self {
        Self {
            version: REGISTRY_VERSION,
            plugins: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateStatus {
    UpToDate,
    Available,
    NotInstalled,
    Unmanaged,
}

pub fn update_status(installed: Option<&InstalledPlugin>, catalog: &Plugin) -> UpdateStatus {
    let Some(installed) = installed else {
        return UpdateStatus::NotInstalled;
    };
    if installed.source.is_empty() {
        return UpdateStatus::Unmanaged;
    }
    if installed.sha256.eq_ignore_ascii_case(&catalog.sha256) {
        UpdateStatus::UpToDate
    } else if compare_versions(&catalog.version, &installed.version).is_gt()
        || compare_versions(&catalog.version, &installed.version).is_eq()
    {
        UpdateStatus::Available
    } else {
        UpdateStatus::UpToDate
    }
}

fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let parse = |s: &str| semver::Version::parse(s.trim_start_matches(['v', 'V']));
    if let (Ok(a), Ok(b)) = (parse(left), parse(right)) {
        return a.cmp_precedence(&b);
    }
    fn parts(value: &str) -> Vec<u64> {
        value
            .trim_start_matches(['v', 'V'])
            .split(|character: char| !character.is_ascii_digit())
            .filter(|part| !part.is_empty())
            .take(8)
            .map(|part| part.parse().unwrap_or(u64::MAX))
            .collect()
    }
    let mut left = parts(left);
    let mut right = parts(right);
    let length = left.len().max(right.len());
    left.resize(length, 0);
    right.resize(length, 0);
    left.cmp(&right)
}

pub fn valid_source_url(value: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 2048 || value.chars().any(char::is_control) {
        return Err(crate::tr!("Укажите HTTPS-адрес каталога плагинов.").into());
    }
    let uri = glib::Uri::parse(value, glib::UriFlags::ENCODED)
        .map_err(|_| crate::tr!("Некорректный адрес каталога плагинов.").to_owned())?;
    if !uri.scheme().eq_ignore_ascii_case("https")
        || uri.host().is_none_or(|host| host.is_empty())
        || uri.userinfo().is_some()
        || uri.fragment().is_some()
    {
        return Err(crate::tr!(
            "Каталоги и пакеты плагинов загружаются только по HTTPS без логина в адресе."
        )
        .into());
    }
    Ok(())
}

pub fn enabled_source_urls(sources: &[PluginSource]) -> Vec<String> {
    sources
        .iter()
        .filter(|source| source.enabled)
        .map(|source| source.url.clone())
        .collect()
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn valid_text(value: &str, min: usize, max: usize) -> bool {
    let length = value.chars().count();
    length >= min && length <= max && !value.chars().any(char::is_control)
}

fn single_name(value: &str) -> bool {
    let mut components = Path::new(value).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

pub(crate) fn has_plugin_extension(path: &Path) -> bool {
    has_plugin_extension_for(path, PluginType::Wdx)
}

pub(crate) fn has_plugin_extension_for(path: &Path, plugin_type: PluginType) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| {
            plugin_type
                .extensions()
                .contains(&value.to_ascii_lowercase().as_str())
        })
}

fn is_plugin_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| PLUGIN_EXTENSIONS.contains(&value.to_ascii_lowercase().as_str()))
}

fn inferred_plugin_type(entry: &str) -> PluginType {
    let extension = Path::new(entry)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("wcx") => PluginType::Wcx,
        Some("wlx" | "wlx64") => PluginType::Wlx,
        Some("wfx" | "wfx64") => PluginType::Wfx,
        _ => PluginType::Wdx,
    }
}

fn sanitize_relative(value: &str) -> Option<PathBuf> {
    if value.is_empty() || value.contains('\\') || value.chars().any(char::is_control) {
        return None;
    }
    let path = PathBuf::from(value);
    if path.is_absolute()
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(path)
}

pub fn parse_catalog(text: &str) -> Result<Vec<Plugin>, String> {
    let catalog = serde_json::from_str::<CatalogFile>(text).map_err(|error| {
        crate::trf!(
            "Не удалось разобрать каталог плагинов: {error}",
            error = error
        )
    })?;
    let entries = match catalog {
        CatalogFile::Envelope { plugins } => plugins,
        CatalogFile::List(plugins) => plugins,
    };
    let total = entries.len();
    let mut ids = HashSet::new();
    let plugins = entries
        .into_iter()
        .filter(|plugin| plugin.validate().is_ok())
        .filter(|plugin| ids.insert(plugin.id.clone()))
        .take(256)
        .collect::<Vec<_>>();
    if total != 0 && plugins.is_empty() {
        return Err(crate::tr!("В каталоге нет корректных WDX, WCX, WLX и WFX-плагинов.").into());
    }
    Ok(plugins)
}

pub fn fetch_catalog(source: &str) -> Result<Vec<Plugin>, String> {
    valid_source_url(source)?;
    let temp = tempfile::NamedTempFile::new().map_err(|error| {
        crate::trf!("Не удалось создать временный файл: {error}", error = error)
    })?;
    download(source, temp.path(), MAX_CATALOG_BYTES)?;
    let bytes = fs::read(temp.path())
        .map_err(|error| crate::trf!("Не удалось прочитать каталог: {error}", error = error))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| crate::tr!("Каталог плагинов должен быть в кодировке UTF-8.").to_owned())?;
    parse_catalog(&text)
}

fn download(url: &str, destination: &Path, max_bytes: u64) -> Result<(), String> {
    valid_source_url(url)?;
    let output = Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--connect-timeout",
            "15",
            "--max-time",
            "120",
            "--max-filesize",
            &max_bytes.to_string(),
            "--output",
        ])
        .arg(destination)
        .arg(url)
        .output()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                crate::tr!("Для загрузки плагинов установите curl.").to_owned()
            } else {
                crate::trf!("Не удалось запустить curl: {error}", error = error)
            }
        })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            crate::tr!("Не удалось загрузить файл по HTTPS.").into()
        } else {
            crate::trf!("Не удалось загрузить файл: {detail}", detail = detail)
        });
    }
    let size = fs::metadata(destination)
        .map_err(|error| {
            crate::trf!(
                "Не удалось проверить загруженный файл: {error}",
                error = error
            )
        })?
        .len();
    if size == 0 || size > max_bytes {
        return Err(crate::tr!("Загруженный файл пуст или превышает допустимый размер.").into());
    }
    Ok(())
}

#[cfg(test)]
fn sha256(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|error| {
        crate::trf!(
            "Не удалось открыть загруженный файл: {error}",
            error = error
        )
    })?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| crate::trf!("Не удалось проверить SHA-256: {error}", error = error))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub fn plugins_dir() -> Result<PathBuf, String> {
    let root = glib::user_data_dir().join("ar4ycommander/plugins");
    if let Ok(metadata) = fs::symlink_metadata(&root) {
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(crate::tr!("Папка плагинов имеет недопустимый тип.").into());
        }
    } else {
        fs::create_dir_all(&root).map_err(|error| {
            crate::trf!("Не удалось создать папку плагинов: {error}", error = error)
        })?;
    }
    Ok(root)
}

pub fn managed_plugin_path(id: &str) -> Result<Option<PathBuf>, String> {
    if !valid_id(id) {
        return Err(crate::tr!("Недопустимый идентификатор плагина.").into());
    }
    let directory = plugins_dir()?.join(id);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err(crate::tr!("Папка плагина имеет недопустимый тип.").into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(crate::trf!(
                "Не удалось проверить папку плагина: {error}",
                error = error
            ));
        }
    }
    let mut files = Vec::new();
    collect_plugin_files(&directory, &directory, 0, None, &mut files)?;
    files.sort();
    Ok(files
        .into_iter()
        .next()
        .map(|relative| directory.join(relative)))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub fn allowed_by_allowlist(sha256: &str, allowlist: &[String]) -> bool {
    allowlist.is_empty()
        || allowlist
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(sha256))
}

fn decode_fixed_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
    let value = value.trim();
    if value.len() != N * 2 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0_u8; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn normalize_ed25519_public_key(value: &str) -> Option<String> {
    decode_fixed_hex::<32>(value).map(|bytes| encode_hex(&bytes))
}

pub fn parse_trusted_public_keys(value: &str) -> Result<Vec<String>, String> {
    let mut trusted = Vec::new();
    for value in value
        .split(|character: char| character.is_whitespace() || character == ',')
        .filter(|value| !value.is_empty())
    {
        let Some(key) = normalize_ed25519_public_key(value) else {
            return Err(crate::tr!(
                "Публичный ключ Ed25519 должен содержать 64 шестнадцатеричных символа."
            )
            .into());
        };
        if trusted.contains(&key) {
            continue;
        }
        if trusted.len() >= MAX_TRUSTED_PUBLIC_KEYS {
            return Err(crate::trf!(
                "Можно закрепить не более {count} публичных ключей Ed25519.",
                count = MAX_TRUSTED_PUBLIC_KEYS
            ));
        }
        trusted.push(key);
    }
    Ok(trusted)
}

fn normalize_ed25519_signature(value: &str) -> Option<String> {
    decode_fixed_hex::<64>(value).map(|bytes| encode_hex(&bytes))
}

fn verify_package_signature(
    plugin: &Plugin,
    package: &[u8],
    trusted_keys: &[String],
) -> Result<(), String> {
    if trusted_keys.is_empty() {
        return Ok(());
    }
    let signing_key = plugin
        .signing_key
        .as_deref()
        .and_then(normalize_ed25519_public_key)
        .ok_or_else(|| {
            crate::tr!(
                "Для установки с доверенными ключами плагин должен содержать подпись Ed25519 и signing_key."
            )
            .to_owned()
        })?;
    let trusted = trusted_keys
        .iter()
        .filter_map(|key| normalize_ed25519_public_key(key))
        .any(|key| key == signing_key);
    if !trusted {
        return Err(crate::trf!(
            "Публичный ключ Ed25519 плагина не входит в список доверенных: {signing_key}.",
            signing_key = signing_key
        ));
    }
    let signature = plugin
        .signature
        .as_deref()
        .and_then(normalize_ed25519_signature)
        .ok_or_else(|| {
            crate::tr!("Плагин содержит подпись Ed25519 неверного формата.").to_owned()
        })?;
    let key_bytes = decode_fixed_hex::<32>(&signing_key)
        .ok_or_else(|| crate::tr!("Публичный ключ Ed25519 имеет неверный формат.").to_owned())?;
    let signature_bytes = decode_fixed_hex::<64>(&signature)
        .ok_or_else(|| crate::tr!("Подпись Ed25519 имеет неверный формат.").to_owned())?;
    let verifying_key = VerifyingKey::from_bytes(&key_bytes).map_err(|_| {
        crate::tr!("Публичный ключ Ed25519 не является корректной точкой.").to_owned()
    })?;
    let signature = Signature::from_bytes(&signature_bytes);
    verifying_key
        .verify_strict(package, &signature)
        .map_err(|_| {
            crate::tr!("Подпись Ed25519 не совпадает с загруженным пакетом. Установка отменена.")
                .to_owned()
        })
}

fn lock_registry(root: &Path) -> Result<fs::File, String> {
    let result = (|| -> io::Result<fs::File> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(root.join(".registry.lock"))?;
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        flock(&file, FlockOperation::NonBlockingLockExclusive)?;
        Ok(file)
    })();
    result.map_err(|error| {
        crate::trf!(
            "Не удалось подготовить реестр плагинов: {error}",
            error = error
        )
    })
}

pub fn install_from_source(
    plugin: &Plugin,
    source: &str,
    allowlist: &[String],
    trusted_keys: &[String],
) -> Result<PathBuf, String> {
    validate_install_policy(plugin, source, allowlist)?;
    let root = plugins_dir()?;
    let _lock = lock_registry(&root)?;
    install_in(&root, plugin, source, allowlist, trusted_keys)
}

fn validate_install_policy(
    plugin: &Plugin,
    source: &str,
    allowlist: &[String],
) -> Result<(), String> {
    plugin.validate()?;
    if !source.is_empty() {
        valid_source_url(source)?;
    }
    if !allowed_by_allowlist(&plugin.sha256, allowlist) {
        return Err(crate::tr!(
            "SHA-256 плагина отсутствует в списке разрешённых. Установка отменена."
        )
        .into());
    }
    Ok(())
}

fn registry_with_enabled_dependencies(
    root: &Path,
    plugin: &Plugin,
) -> Result<PluginRegistry, String> {
    let registry = load_registry(root)?;
    let installed = registry
        .plugins
        .iter()
        .filter(|item| item.enabled)
        .map(|item| item.id.as_str())
        .collect::<HashSet<_>>();
    let missing = plugin
        .dependencies
        .iter()
        .filter(|dependency| !installed.contains(dependency.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(crate::trf!(
            "Сначала установите и включите зависимости: {}.",
            missing.join(", ")
        ));
    }
    Ok(registry)
}

fn install_in(
    root: &Path,
    plugin: &Plugin,
    source: &str,
    allowlist: &[String],
    trusted_keys: &[String],
) -> Result<PathBuf, String> {
    validate_install_policy(plugin, source, allowlist)?;
    let registry = registry_with_enabled_dependencies(root, plugin)?;
    let work = tempfile::Builder::new()
        .prefix(".download-")
        .tempdir_in(root)
        .map_err(|error| {
            crate::trf!("Не удалось создать временную папку: {error}", error = error)
        })?;
    let package = work.path().join("package");
    download(&plugin.url, &package, MAX_PACKAGE_BYTES)?;
    install_package_with(
        InstallPackage {
            root,
            plugin,
            source,
            package: &package,
            work: work.path(),
        },
        registry,
        trusted_keys,
        save_registry,
    )
}

#[cfg(test)]
fn install_local_package(
    root: &Path,
    plugin: &Plugin,
    source: &str,
    allowlist: &[String],
    package: &Path,
) -> Result<PathBuf, String> {
    install_local_package_with_policy(root, plugin, source, allowlist, &[], package, save_registry)
}

#[cfg(test)]
fn install_local_package_with_save(
    root: &Path,
    plugin: &Plugin,
    source: &str,
    allowlist: &[String],
    package: &Path,
    save: impl FnOnce(&Path, &PluginRegistry) -> Result<(), String>,
) -> Result<PathBuf, String> {
    install_local_package_with_policy(root, plugin, source, allowlist, &[], package, save)
}

#[cfg(test)]
fn install_local_package_with_trust(
    root: &Path,
    plugin: &Plugin,
    source: &str,
    allowlist: &[String],
    trusted_keys: &[String],
    package: &Path,
) -> Result<PathBuf, String> {
    install_local_package_with_policy(
        root,
        plugin,
        source,
        allowlist,
        trusted_keys,
        package,
        save_registry,
    )
}

#[cfg(test)]
fn install_local_package_with_policy(
    root: &Path,
    plugin: &Plugin,
    source: &str,
    allowlist: &[String],
    trusted_keys: &[String],
    package: &Path,
    save: impl FnOnce(&Path, &PluginRegistry) -> Result<(), String>,
) -> Result<PathBuf, String> {
    validate_install_policy(plugin, source, allowlist)?;
    let registry = registry_with_enabled_dependencies(root, plugin)?;
    let work = tempfile::Builder::new()
        .prefix(".download-")
        .tempdir_in(root)
        .map_err(|error| {
            crate::trf!("Не удалось создать временную папку: {error}", error = error)
        })?;
    install_package_with(
        InstallPackage {
            root,
            plugin,
            source,
            package,
            work: work.path(),
        },
        registry,
        trusted_keys,
        save,
    )
}

struct InstallPackage<'a> {
    root: &'a Path,
    plugin: &'a Plugin,
    source: &'a str,
    package: &'a Path,
    work: &'a Path,
}

fn install_package_with(
    installation: InstallPackage<'_>,
    mut registry: PluginRegistry,
    trusted_keys: &[String],
    save: impl FnOnce(&Path, &PluginRegistry) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let InstallPackage {
        root,
        plugin,
        source,
        package,
        work,
    } = installation;
    let mut package_bytes = Vec::new();
    crate::file_commands::regular(package)
        .and_then(|file| {
            file.take(MAX_PACKAGE_BYTES + 1)
                .read_to_end(&mut package_bytes)
        })
        .map_err(|error| {
            crate::trf!(
                "Не удалось прочитать пакет для проверки подписи: {error}",
                error = error
            )
        })?;
    if package_bytes.is_empty() || package_bytes.len() as u64 > MAX_PACKAGE_BYTES {
        return Err(crate::tr!("Загруженный файл пуст или превышает допустимый размер.").into());
    }
    let actual: String = Sha256::digest(&package_bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if !actual.eq_ignore_ascii_case(&plugin.sha256) {
        return Err(crate::trf!(
            "SHA-256 не совпадает. Ожидалось {expected}, получено {actual}. Установка отменена.",
            expected = plugin.sha256.to_lowercase(),
            actual = actual
        ));
    }
    verify_package_signature(plugin, &package_bytes, trusted_keys)?;
    let verified = work.join("verified-package");
    fs::write(&verified, &package_bytes).map_err(|error| error.to_string())?;
    drop(package_bytes);
    let package = verified.as_path();

    let final_dir = root.join(&plugin.id);
    let staged_root = if plugin.is_archive() {
        let extracted = work.join("extracted");
        crate::archive::extract_limited(
            package,
            FileIdentity::from_path(package).map_err(|error| {
                crate::trf!("Не удалось проверить архив: {error}", error = error)
            })?,
            &extracted,
            MAX_PLUGIN_EXPANDED_BYTES,
        )
        .map_err(|error| {
            crate::trf!(
                "Не удалось безопасно распаковать плагин: {error}",
                error = error
            )
        })?;
        locate_plugin(&extracted, plugin)?;
        extracted
    } else {
        let name = plugin.download_name()?;
        let staged = work.join("plugin");
        fs::create_dir(&staged).map_err(|error| {
            crate::trf!("Не удалось подготовить установку: {error}", error = error)
        })?;
        let destination = staged.join(&name);
        fs::copy(package, &destination)
            .map_err(|error| crate::trf!("Не удалось сохранить плагин: {error}", error = error))?;
        staged
    };
    let relative = locate_plugin(&staged_root, plugin)?;
    let installed_in_stage = staged_root.join(&relative);
    if !valid_plugin_file(
        &installed_in_stage,
        plugin
            .kind()
            .ok_or_else(|| crate::tr!("Плагин имеет неподдерживаемый тип.").to_owned())?,
    ) {
        return Err(crate::tr!("После установки файл плагина не найден.").into());
    }
    let previous_entry = registry
        .plugins
        .iter()
        .find(|item| item.id == plugin.id)
        .cloned();
    let backup = replace_directory(&staged_root, &final_dir, &plugin.id)?;
    let previous = backup.as_ref().map(|backup| {
        let directory = backup
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        previous_entry
            .as_ref()
            .map(|entry| BackupVersion {
                version: entry.version.clone(),
                sha256: entry.sha256.clone(),
                entry: entry.entry.clone(),
                directory: directory.clone(),
                installed_at: entry.installed_at,
                dependencies: entry.dependencies.clone(),
                plugin_type: entry.plugin_type,
            })
            .unwrap_or_else(|| BackupVersion {
                version: "unknown".into(),
                sha256: String::new(),
                entry: relative.to_string_lossy().into_owned(),
                directory,
                installed_at: 0,
                dependencies: Vec::new(),
                plugin_type: plugin.kind().unwrap_or_default(),
            })
    });
    let installed = InstalledPlugin {
        id: plugin.id.clone(),
        name: plugin.name.clone(),
        version: plugin.version.clone(),
        source: source.to_owned(),
        sha256: plugin.sha256.to_ascii_lowercase(),
        entry: relative.to_string_lossy().into_owned(),
        plugin_type: plugin.kind().unwrap_or_default(),
        dependencies: plugin.dependencies.clone(),
        enabled: true,
        installed_at: now_unix(),
        previous,
    };
    registry.plugins.retain(|item| item.id != plugin.id);
    registry.plugins.push(installed);
    registry
        .plugins
        .sort_by(|left, right| left.id.cmp(&right.id));
    if let Err(error) = save(root, &registry) {
        // Keep the filesystem consistent if the registry could not be persisted.
        let _ = fs::remove_dir_all(&final_dir);
        if let Some(backup) = backup {
            let _ = fs::rename(&backup, &final_dir);
        }
        return Err(error);
    }
    let installed = final_dir.join(&relative);
    if !installed.is_file()
        || fs::symlink_metadata(&installed).is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err(crate::tr!("После установки файл плагина не найден.").into());
    }
    Ok(installed)
}

fn locate_plugin(root: &Path, plugin: &Plugin) -> Result<PathBuf, String> {
    let plugin_type = plugin
        .kind()
        .ok_or_else(|| crate::tr!("Плагин имеет неподдерживаемый тип.").to_owned())?;
    if let Some(entry) = &plugin.entry {
        let relative = sanitize_relative(entry)
            .ok_or_else(|| crate::tr!("Недопустимый путь плагина в каталоге.").to_owned())?;
        let candidate = root.join(&relative);
        if valid_plugin_file(&candidate, plugin_type) {
            return Ok(relative);
        }
        return Err(crate::trf!(
            "В архиве нет указанного файла плагина «{entry}».",
            entry = entry
        ));
    }
    let mut files = Vec::new();
    collect_plugin_files(root, root, 0, Some(plugin_type), &mut files)?;
    files.sort();
    match files.len() {
        0 => Err(crate::tr!(
            "В архиве не найден файл .wdx, .wcx, .wlx, .wlx64, .wfx, .wfx64, .so или .lua."
        )
        .into()),
        1 => Ok(files.remove(0)),
        count => Err(crate::trf!(
            "В архиве найдено несколько плагинов ({count}). Укажите нужный файл в поле entry.",
            count = count
        )),
    }
}

fn collect_plugin_files(
    root: &Path,
    directory: &Path,
    depth: usize,
    plugin_type: Option<PluginType>,
    files: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > MAX_PLUGIN_DEPTH || files.len() > MAX_SCAN_FILES {
        return Err(crate::tr!("Содержимое архива слишком большое или вложенное.").into());
    }
    for entry in fs::read_dir(directory)
        .map_err(|error| crate::trf!("Не удалось проверить архив: {error}", error = error))?
    {
        let entry = entry
            .map_err(|error| crate::trf!("Не удалось проверить архив: {error}", error = error))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| crate::trf!("Не удалось проверить архив: {error}", error = error))?;
        if metadata.file_type().is_symlink() {
            return Err(crate::tr!(
                "Архив плагина содержит символическую ссылку. Установка отменена."
            )
            .into());
        }
        if metadata.is_dir() {
            collect_plugin_files(root, &path, depth + 1, plugin_type, files)?;
        } else if metadata.is_file()
            && plugin_type.map_or_else(
                || is_plugin_extension(&path),
                |plugin_type| has_plugin_extension_for(&path, plugin_type),
            )
        {
            let relative = path
                .strip_prefix(root)
                .map_err(|_| crate::tr!("Недопустимый путь плагина в архиве.").to_owned())?
                .to_path_buf();
            files.push(relative);
            if files.len() > MAX_SCAN_FILES {
                return Err(crate::tr!("В архиве слишком много файлов.").into());
            }
        }
    }
    Ok(())
}

fn valid_plugin_file(path: &Path, plugin_type: PluginType) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_file()
            && !metadata.file_type().is_symlink()
            && has_plugin_extension_for(path, plugin_type)
    })
}

fn replace_directory(
    source: &Path,
    destination: &Path,
    id: &str,
) -> Result<Option<PathBuf>, String> {
    let parent = destination
        .parent()
        .ok_or_else(|| crate::tr!("У папки плагина нет родительской папки.").to_owned())?;
    let backup = parent.join(format!(".backup-{id}"));
    let had_old = match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            match fs::symlink_metadata(&backup) {
                Ok(old) if old.is_dir() && !old.file_type().is_symlink() => {
                    fs::remove_dir_all(&backup).map_err(|error| {
                        crate::trf!(
                            "Не удалось удалить прежнюю резервную копию плагина: {error}",
                            error = error
                        )
                    })?;
                }
                Ok(_) => {
                    return Err(
                        crate::tr!("Резервная копия плагина имеет недопустимый тип.").into(),
                    );
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(crate::trf!(
                        "Не удалось проверить резервную копию плагина: {error}",
                        error = error
                    ));
                }
            }
            fs::rename(destination, &backup).map_err(|error| {
                crate::trf!(
                    "Не удалось заменить старую версию плагина: {error}",
                    error = error
                )
            })?;
            true
        }
        Ok(_) => return Err(crate::tr!("Папка плагина имеет недопустимый тип.").into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(crate::trf!(
                "Не удалось проверить папку плагина: {error}",
                error = error
            ));
        }
    };
    if let Err(error) = fs::rename(source, destination) {
        if had_old {
            let _ = fs::rename(&backup, destination);
        }
        return Err(crate::trf!(
            "Не удалось установить плагин: {error}",
            error = error
        ));
    }
    Ok(had_old.then_some(backup))
}

fn registry_path(root: &Path) -> PathBuf {
    root.join(REGISTRY_FILE)
}

fn load_registry(root: &Path) -> Result<PluginRegistry, String> {
    let path = registry_path(root);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(PluginRegistry::default());
        }
        Err(error) => {
            return Err(crate::trf!(
                "Не удалось проверить реестр плагинов: {error}",
                error = error
            ));
        }
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 1024 * 1024 {
        return Err(crate::tr!("Реестр плагинов имеет недопустимый размер или тип.").into());
    }
    let mut text = String::new();
    crate::file_commands::regular(&path)
        .and_then(|file| file.take(1024 * 1024 + 1).read_to_string(&mut text))
        .map_err(|error| {
            crate::trf!(
                "Не удалось прочитать реестр плагинов: {error}",
                error = error
            )
        })?;
    if text.len() > 1024 * 1024 {
        return Err(crate::tr!("Реестр плагинов имеет недопустимый размер или тип.").into());
    }
    let mut registry = serde_json::from_str::<PluginRegistry>(&text).map_err(|error| {
        crate::trf!(
            "Не удалось разобрать реестр плагинов: {error}",
            error = error
        )
    })?;
    if registry.version != REGISTRY_VERSION {
        return Err(crate::tr!("Версия реестра плагинов не поддерживается.").into());
    }
    let mut ids = HashSet::new();
    for plugin in &mut registry.plugins {
        let entry = sanitize_relative(&plugin.entry)
            .ok_or_else(|| crate::tr!("В реестре плагинов найден недопустимый путь.").to_owned())?;
        plugin.entry = entry.to_string_lossy().into_owned();
        if plugin.plugin_type == PluginType::Wdx {
            plugin.plugin_type = inferred_plugin_type(&plugin.entry);
        }
        if let Some(previous) = &mut plugin.previous {
            if previous.plugin_type == PluginType::Wdx {
                previous.plugin_type = inferred_plugin_type(&previous.entry);
            }
        }
        if !valid_id(&plugin.id) || !ids.insert(plugin.id.clone()) {
            return Err(crate::tr!("Реестр плагинов содержит недопустимые идентификаторы.").into());
        }
    }
    Ok(registry)
}

fn save_registry(root: &Path, registry: &PluginRegistry) -> Result<(), String> {
    let data = serde_json::to_vec_pretty(registry).map_err(|error| {
        crate::trf!(
            "Не удалось подготовить реестр плагинов: {error}",
            error = error
        )
    })?;
    if data.len() > 1024 * 1024 {
        return Err(crate::tr!("Реестр плагинов превышает допустимый размер.").into());
    }
    let mut temp = tempfile::NamedTempFile::new_in(root).map_err(|error| {
        crate::trf!(
            "Не удалось создать временный реестр плагинов: {error}",
            error = error
        )
    })?;
    std::io::Write::write_all(&mut temp, &data).map_err(|error| {
        crate::trf!(
            "Не удалось записать реестр плагинов: {error}",
            error = error
        )
    })?;
    temp.as_file().sync_all().map_err(|error| {
        crate::trf!(
            "Не удалось синхронизировать реестр плагинов: {error}",
            error = error
        )
    })?;
    temp.persist(registry_path(root)).map_err(|error| {
        crate::trf!(
            "Не удалось атомарно сохранить реестр плагинов: {error}",
            error = error.error
        )
    })?;
    Ok(())
}

pub fn installed_plugins() -> Result<Vec<InstalledPlugin>, String> {
    load_registry(&plugins_dir()?).map(|registry| registry.plugins)
}

fn installed_plugin_path_in(root: &Path, installed: &InstalledPlugin) -> Result<PathBuf, String> {
    let relative = sanitize_relative(&installed.entry)
        .ok_or_else(|| crate::tr!("В реестре плагинов найден недопустимый путь.").to_owned())?;
    let path = root.join(&installed.id).join(relative);
    if !valid_plugin_file(&path, installed.plugin_type) {
        return Err(crate::tr!("Подключённый файл плагина не найден.").into());
    }
    Ok(path)
}

fn managed_directories(root: &Path, id: &str) -> (PathBuf, PathBuf, PathBuf) {
    (
        root.join(id),
        root.join(format!(".backup-{id}")),
        root.join(format!(".rollback-{id}")),
    )
}

fn enabled_dependents(registry: &PluginRegistry, id: &str) -> Vec<String> {
    registry
        .plugins
        .iter()
        .filter(|plugin| {
            plugin.enabled
                && plugin.id != id
                && plugin
                    .dependencies
                    .iter()
                    .any(|dependency| dependency == id)
        })
        .map(|plugin| plugin.id.clone())
        .collect()
}

fn ensure_not_required_by_enabled_dependents(
    registry: &PluginRegistry,
    id: &str,
) -> Result<(), String> {
    let dependents = enabled_dependents(registry, id);
    if dependents.is_empty() {
        return Ok(());
    }
    Err(crate::trf!(
        "Плагин «{id}» нужен включённым плагинам: {dependents}. Сначала отключите или удалите их.",
        id = id,
        dependents = dependents.join(", ")
    ))
}

fn ensure_dependencies_enabled(
    registry: &PluginRegistry,
    id: &str,
    dependencies: &[String],
) -> Result<(), String> {
    let enabled = registry
        .plugins
        .iter()
        .filter(|plugin| plugin.enabled)
        .map(|plugin| plugin.id.as_str())
        .collect::<HashSet<_>>();
    let missing = dependencies
        .iter()
        .filter(|dependency| dependency.as_str() != id && !enabled.contains(dependency.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    Err(crate::trf!(
        "Сначала установите и включите зависимости: {}.",
        missing.join(", ")
    ))
}

pub fn set_enabled(root: &Path, id: &str, enabled: bool) -> Result<Option<PathBuf>, String> {
    let _lock = lock_registry(root)?;
    if !valid_id(id) {
        return Err(crate::tr!("Недопустимый идентификатор плагина.").into());
    }
    let mut registry = load_registry(root)?;
    if !enabled {
        ensure_not_required_by_enabled_dependents(&registry, id)?;
    }
    let plugin = registry
        .plugins
        .iter_mut()
        .find(|plugin| plugin.id == id)
        .ok_or_else(|| crate::tr!("Плагин отсутствует в реестре установленных.").to_owned())?;
    let path = if enabled {
        Some(installed_plugin_path_in(root, plugin)?)
    } else {
        None
    };
    plugin.enabled = enabled;
    save_registry(root, &registry)?;
    Ok(path)
}

pub fn rollback(root: &Path, id: &str) -> Result<PathBuf, String> {
    let _lock = lock_registry(root)?;
    if !valid_id(id) {
        return Err(crate::tr!("Недопустимый идентификатор плагина.").into());
    }
    let mut registry = load_registry(root)?;
    let index = registry
        .plugins
        .iter()
        .position(|plugin| plugin.id == id)
        .ok_or_else(|| crate::tr!("Плагин отсутствует в реестре установленных.").to_owned())?;
    let current = registry.plugins[index].clone();
    let previous = current
        .previous
        .clone()
        .ok_or_else(|| crate::tr!("Для этого плагина нет версии для отката.").to_owned())?;
    if current.enabled {
        ensure_dependencies_enabled(&registry, id, &previous.dependencies)?;
    }
    let expected_backup = format!(".backup-{id}");
    if Path::new(&previous.directory)
        .file_name()
        .is_none_or(|name| name != std::ffi::OsStr::new(&expected_backup))
        || previous.directory.contains('/')
        || previous.directory.contains('\\')
    {
        return Err(crate::tr!("Путь резервной копии плагина недопустим.").into());
    }
    let (current_dir, backup_dir, rollback_dir) = managed_directories(root, id);
    if !current_dir.is_dir() || !backup_dir.is_dir() {
        return Err(crate::tr!("Файлы предыдущей версии плагина не найдены.").into());
    }
    match fs::symlink_metadata(&rollback_dir) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(&rollback_dir).map_err(|error| {
                crate::trf!(
                    "Не удалось подготовить откат плагина: {error}",
                    error = error
                )
            })?;
        }
        Ok(_) => {
            return Err(
                crate::tr!("Временная папка отката плагина имеет недопустимый тип.").into(),
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(crate::trf!(
                "Не удалось проверить временную папку отката: {error}",
                error = error
            ));
        }
    }
    fs::rename(&current_dir, &rollback_dir)
        .map_err(|error| crate::trf!("Не удалось начать откат плагина: {error}", error = error))?;
    if let Err(error) = fs::rename(&backup_dir, &current_dir) {
        let _ = fs::rename(&rollback_dir, &current_dir);
        return Err(crate::trf!(
            "Не удалось восстановить предыдущую версию плагина: {error}",
            error = error
        ));
    }
    if let Err(error) = fs::rename(&rollback_dir, &backup_dir) {
        let _ = fs::rename(&current_dir, &backup_dir);
        let _ = fs::rename(&rollback_dir, &current_dir);
        return Err(crate::trf!(
            "Не удалось сохранить заменённую версию плагина: {error}",
            error = error
        ));
    }
    let mut restored = registry.plugins[index].clone();
    restored.version = previous.version;
    restored.sha256 = previous.sha256;
    restored.entry = previous.entry;
    restored.plugin_type = previous.plugin_type;
    restored.installed_at = previous.installed_at;
    restored.dependencies = previous.dependencies;
    restored.previous = Some(BackupVersion {
        version: current.version,
        sha256: current.sha256,
        entry: current.entry,
        directory: format!(".backup-{id}"),
        installed_at: current.installed_at,
        dependencies: current.dependencies,
        plugin_type: current.plugin_type,
    });
    if let Err(error) = installed_plugin_path_in(root, &restored) {
        let _ = fs::rename(&current_dir, &rollback_dir);
        let _ = fs::rename(&backup_dir, &current_dir);
        let _ = fs::rename(&rollback_dir, &backup_dir);
        return Err(error);
    }
    registry.plugins[index] = restored.clone();
    if let Err(error) = save_registry(root, &registry) {
        let _ = fs::rename(&current_dir, &rollback_dir);
        let _ = fs::rename(&backup_dir, &current_dir);
        let _ = fs::rename(&rollback_dir, &backup_dir);
        return Err(error);
    }
    installed_plugin_path_in(root, &restored)
}

pub fn remove_installed(root: &Path, id: &str) -> Result<bool, String> {
    let _lock = lock_registry(root)?;
    remove_installed_with_save(root, id, save_registry)
}

fn remove_installed_with_save(
    root: &Path,
    id: &str,
    save: impl FnOnce(&Path, &PluginRegistry) -> Result<(), String>,
) -> Result<bool, String> {
    if !valid_id(id) {
        return Err(crate::tr!("Недопустимый идентификатор плагина.").into());
    }
    let mut registry = load_registry(root)?;
    ensure_not_required_by_enabled_dependents(&registry, id)?;
    let existed = registry.plugins.iter().any(|plugin| plugin.id == id);
    let (current, backup, rollback) = managed_directories(root, id);
    let mut directories = Vec::new();
    for directory in [&current, &backup, &rollback] {
        match fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                directories.push(directory.clone());
            }
            Ok(_) => {
                return Err(crate::tr!("Папка плагина имеет недопустимый тип.").into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(crate::trf!(
                    "Не удалось проверить папку плагина: {error}",
                    error = error
                ));
            }
        }
    }

    // Move the old versions aside before persisting the registry. If the registry
    // cannot be written, they can be restored without losing the installed files.
    let quarantine = tempfile::Builder::new()
        .prefix(".remove-")
        .tempdir_in(root)
        .map_err(|error| {
            crate::trf!(
                "Не удалось подготовить удаление плагина: {error}",
                error = error
            )
        })?;
    let mut moved = Vec::with_capacity(directories.len());
    for directory in directories {
        let Some(name) = directory.file_name() else {
            let _ = restore_quarantined_directories(&moved);
            return Err(crate::tr!("Не удалось определить имя папки плагина.").into());
        };
        let target = quarantine.path().join(name);
        if let Err(error) = fs::rename(&directory, &target) {
            if let Err(restore_error) = restore_quarantined_directories(&moved) {
                let quarantine_path = quarantine.keep();
                return Err(crate::trf!(
                    "Не удалось удалить файлы плагина: {error}. Не удалось восстановить файлы: {restore_error}. Они сохранены в {}.",
                    error = error,
                    restore_error = restore_error,
                    quarantine_path.display()
                ));
            }
            return Err(crate::trf!(
                "Не удалось удалить файлы плагина: {error}",
                error = error
            ));
        }
        moved.push((directory, target));
    }

    registry.plugins.retain(|plugin| plugin.id != id);
    if let Err(error) = save(root, &registry) {
        if let Err(restore_error) = restore_quarantined_directories(&moved) {
            let quarantine_path = quarantine.keep();
            return Err(crate::trf!(
                "Не удалось сохранить реестр плагинов: {error}. Не удалось восстановить файлы плагина: {restore_error}. Они сохранены в {}.",
                error = error,
                restore_error = restore_error,
                quarantine_path.display()
            ));
        }
        return Err(error);
    }
    Ok(existed)
}

fn restore_quarantined_directories(moved: &[(PathBuf, PathBuf)]) -> Result<(), String> {
    for (original, quarantined) in moved.iter().rev() {
        fs::rename(quarantined, original).map_err(|error| {
            crate::trf!(
                "Не удалось восстановить файлы плагина: {error}",
                error = error
            )
        })?;
    }
    Ok(())
}

pub fn sync_managed_wdx(settings: &crate::settings::Settings, root: &Path) {
    let mut paths = settings
        .wdx_plugins()
        .into_iter()
        .filter(|path| !Path::new(path).starts_with(root))
        .collect::<Vec<_>>();
    if let Ok(registry) = load_registry(root) {
        for plugin in registry
            .plugins
            .into_iter()
            .filter(|plugin| plugin.enabled && plugin.plugin_type == PluginType::Wdx)
        {
            if let Ok(path) = installed_plugin_path_in(root, &plugin) {
                let path = path.to_string_lossy().into_owned();
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
    }
    settings.set_wdx_plugins(&paths);
}

pub fn enabled_plugins(plugin_type: PluginType) -> Result<Vec<(InstalledPlugin, PathBuf)>, String> {
    let root = plugins_dir()?;
    Ok(load_registry(&root)?
        .plugins
        .into_iter()
        .filter(|plugin| plugin.enabled && plugin.plugin_type == plugin_type)
        .filter_map(|plugin| {
            let path = installed_plugin_path_in(&root, &plugin).ok()?;
            Some((plugin, path))
        })
        .collect())
}

pub fn enabled_plugin_paths(plugin_type: PluginType) -> Vec<PathBuf> {
    enabled_plugins(plugin_type)
        .unwrap_or_default()
        .into_iter()
        .map(|(_, path)| path)
        .collect()
}

/// Give each module a private, persistent configuration directory outside the
/// package tree. Some WFX modules use a fixed filename next to the host INI.
pub fn plugin_ini(plugin_type: PluginType, id: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    if !valid_id(id) {
        return Err(crate::tr!("Недопустимый идентификатор плагина.").into());
    }
    let dir = glib::user_config_dir()
        .join("ar4ycommander/plugins")
        .join(plugin_type.as_str())
        .join(id);
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)
        .map_err(|error| error.to_string())?;
    let path = dir.join("ar4ycommander.ini");
    if path.as_os_str().len() >= 260 {
        return Err(crate::tr!("Слишком длинный путь к файлу настроек плагина.").into());
    }
    Ok(path)
}

pub fn install_plan(
    plugin: &Plugin,
    catalog: &[Plugin],
    installed: &[InstalledPlugin],
) -> Result<Vec<Plugin>, String> {
    plugin.validate()?;
    let installed_enabled = installed
        .iter()
        .filter(|item| item.enabled)
        .map(|item| item.id.as_str())
        .collect::<HashSet<_>>();
    let catalog_by_id = catalog
        .iter()
        .map(|item| (item.id.as_str(), item))
        .collect::<HashMap<_, _>>();
    let mut states = HashMap::<String, u8>::new();
    let mut plan = Vec::new();
    fn visit(
        current: &Plugin,
        catalog: &HashMap<&str, &Plugin>,
        installed_enabled: &HashSet<&str>,
        states: &mut HashMap<String, u8>,
        plan: &mut Vec<Plugin>,
    ) -> Result<(), String> {
        match states.get(&current.id).copied() {
            Some(1) => {
                return Err(crate::trf!(
                    "Обнаружена циклическая зависимость плагинов: {}.",
                    current.id
                ));
            }
            Some(2) => return Ok(()),
            _ => {}
        }
        states.insert(current.id.clone(), 1);
        for dependency in &current.dependencies {
            if dependency == &current.id {
                return Err(crate::tr!("Плагин не может зависеть от самого себя.").into());
            }
            if states.get(dependency) == Some(&1) {
                return Err(crate::trf!(
                    "Обнаружена циклическая зависимость плагинов: {} → {}.",
                    current.id,
                    dependency
                ));
            }
            if installed_enabled.contains(dependency.as_str()) {
                continue;
            }
            let dependency_plugin = catalog.get(dependency.as_str()).ok_or_else(|| {
                crate::trf!(
                    "Не найдена зависимость плагина «{}»: {}.",
                    current.id,
                    dependency
                )
            })?;
            visit(dependency_plugin, catalog, installed_enabled, states, plan)?;
        }
        states.insert(current.id.clone(), 2);
        plan.push(current.clone());
        Ok(())
    }
    visit(
        plugin,
        &catalog_by_id,
        &installed_enabled,
        &mut states,
        &mut plan,
    )?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::io::Write;

    fn plugin(value: serde_json::Value) -> Result<Vec<Plugin>, String> {
        parse_catalog(&value.to_string())
    }

    #[test]
    fn validates_catalog_entries_and_rejects_unsafe_links() {
        let good = serde_json::json!({
            "plugins": [{
                "id": "exif",
                "name": "EXIF",
                "description": "Metadata",
                "version": "1.0.0",
                "type": "wdx",
                "url": "https://example.org/exif.zip",
                "sha256": "a".repeat(64),
                "archive": true,
                "entry": "exif.wdx"
            }]
        });
        assert_eq!(plugin(good).unwrap().len(), 1);

        for url in [
            "http://example.org/exif.zip",
            "https://user@example.org/exif.zip",
            "https://example.org/exif.zip#fragment",
        ] {
            let bad = serde_json::json!({
                "plugins": [{
                    "id": "exif", "name": "EXIF", "version": "1", "type": "wdx",
                    "url": url, "sha256": "a".repeat(64)
                }]
            });
            assert!(plugin(bad).is_err(), "{url}");
        }
    }

    #[test]
    fn accepts_only_single_normal_component_for_direct_files() {
        assert!(single_name("plugin.wdx"));
        assert!(!single_name("../plugin.wdx"));
        assert!(!single_name("folder/plugin.wdx"));
        assert_eq!(
            sanitize_relative("folder/plugin.wdx"),
            Some(PathBuf::from("folder/plugin.wdx"))
        );
        assert_eq!(sanitize_relative("../plugin.wdx"), None);
    }

    #[test]
    fn recognizes_plugin_extensions_case_insensitively() {
        for name in [
            "plugin.wdx",
            "plugin.WDX",
            "plugin.so",
            "plugin.SO",
            "plugin.lua",
            "plugin.LUA",
        ] {
            assert!(has_plugin_extension(Path::new(name)), "{name}");
        }
        for name in ["plugin.dll", "plugin.wdx.bak", "plugin"] {
            assert!(!has_plugin_extension(Path::new(name)), "{name}");
        }
        for (plugin_type, names) in [
            (
                PluginType::Wcx,
                &["plugin.wcx", "plugin.WCX", "plugin.so"][..],
            ),
            (
                PluginType::Wlx,
                &["plugin.wlx", "plugin.WLX64", "plugin.so"][..],
            ),
            (
                PluginType::Wfx,
                &["plugin.wfx", "plugin.WFX64", "plugin.so"][..],
            ),
        ] {
            for name in names {
                assert!(
                    has_plugin_extension_for(Path::new(name), plugin_type),
                    "{plugin_type:?}: {name}"
                );
            }
        }
    }

    #[test]
    fn catalog_accepts_supported_types_and_enforces_type_specific_extensions() {
        for (plugin_type, extension, expected) in [
            ("wcx", "wcx", PluginType::Wcx),
            ("wlx", "wlx64", PluginType::Wlx),
            ("wfx", "wfx64", PluginType::Wfx),
        ] {
            let catalog = serde_json::json!({
                "plugins": [{
                    "id": "plugin",
                    "name": "Plugin",
                    "version": "1.0.0",
                    "type": plugin_type,
                    "url": format!("https://example.org/plugin.{extension}"),
                    "sha256": "b".repeat(64)
                }]
            });
            let parsed = plugin(catalog).unwrap();
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].kind(), Some(expected));
        }

        for (plugin_type, entry) in [
            ("wcx", "plugin.lua"),
            ("wdx", "plugin.wcx"),
            ("wlx", "plugin.wfx"),
            ("wfx", "plugin.wlx64"),
        ] {
            let invalid = serde_json::json!({
                "plugins": [{
                    "id": "bad",
                    "name": "Bad",
                    "version": "1.0.0",
                    "type": plugin_type,
                    "url": "https://example.org/plugin.bin",
                    "sha256": "c".repeat(64),
                    "entry": entry
                }]
            });
            assert!(plugin(invalid).is_err(), "{plugin_type}: {entry}");
        }
    }

    #[test]
    fn legacy_registry_infers_extended_types_from_entry() -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let entries = [
            ("sevenzip", "sevenzip.wcx", PluginType::Wcx),
            ("fileinfo", "fileinfo.wlx64", PluginType::Wlx),
            ("gvfs", "gvfs.wfx", PluginType::Wfx),
        ];
        for (id, entry, _) in entries {
            fs::create_dir(root.join(id)).map_err(|error| error.to_string())?;
            fs::write(root.join(id).join(entry), b"plugin").map_err(|error| error.to_string())?;
        }
        let plugins = entries
            .iter()
            .map(|(id, entry, _)| {
                serde_json::json!({
                    "id": id,
                    "name": id,
                    "version": "1.0.0",
                    "source": "https://example.org/catalog.json",
                    "sha256": "a".repeat(64),
                    "entry": entry,
                    "enabled": true,
                    "installed_at": 1
                })
            })
            .collect::<Vec<_>>();
        fs::write(
            registry_path(&root),
            serde_json::json!({
                "version": REGISTRY_VERSION,
                "plugins": plugins
            })
            .to_string(),
        )
        .map_err(|error| error.to_string())?;

        let registry = load_registry(&root)?;
        for (id, _, expected) in entries {
            let plugin = registry
                .plugins
                .iter()
                .find(|plugin| plugin.id == id)
                .expect("migrated plugin");
            assert_eq!(plugin.plugin_type, expected);
        }
        Ok(())
    }

    #[test]
    fn managed_wdx_sync_ignores_enabled_wcx() -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        for (directory, entry) in [("exif", "exif.wdx"), ("sevenzip", "sevenzip.wcx")] {
            fs::create_dir(root.join(directory)).map_err(|error| error.to_string())?;
            fs::write(root.join(directory).join(entry), b"plugin")
                .map_err(|error| error.to_string())?;
        }
        let registry = PluginRegistry {
            version: REGISTRY_VERSION,
            plugins: vec![
                installed_fixture("exif", "exif.wdx", PluginType::Wdx),
                installed_fixture("sevenzip", "sevenzip.wcx", PluginType::Wcx),
            ],
        };
        save_registry(&root, &registry)?;
        let settings = crate::settings::Settings::load();
        settings.set_wdx_plugins(&[]);

        sync_managed_wdx(&settings, &root);

        let paths = settings.wdx_plugins();
        assert!(paths.iter().any(|path| path.ends_with("exif.wdx")));
        assert!(!paths.iter().any(|path| path.ends_with("sevenzip.wcx")));
        Ok(())
    }

    fn catalog_plugin(id: &str, version: &str, dependencies: &[&str]) -> Plugin {
        let mut value = serde_json::json!({
            "id": id,
            "name": id,
            "version": version,
            "type": "wdx",
            "url": format!("https://example.org/{id}.wdx"),
            "sha256": format!("{:0>64}", id.len()),
            "dependencies": dependencies
        });
        if id == "exif" {
            value["sha256"] = serde_json::json!("a".repeat(64));
        }
        parse_catalog(&serde_json::json!({ "plugins": [value] }).to_string())
            .unwrap()
            .remove(0)
    }

    fn installed_fixture(id: &str, entry: &str, plugin_type: PluginType) -> InstalledPlugin {
        InstalledPlugin {
            id: id.into(),
            name: id.into(),
            version: "1.0.0".into(),
            source: "https://example.org/catalog.json".into(),
            sha256: "a".repeat(64),
            entry: entry.into(),
            plugin_type,
            dependencies: Vec::new(),
            enabled: true,
            installed_at: 1,
            previous: None,
        }
    }

    fn package_fixture(
        plugin: &mut Plugin,
        contents: &[u8],
    ) -> Result<tempfile::NamedTempFile, String> {
        let mut package = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
        package
            .write_all(contents)
            .map_err(|error| error.to_string())?;
        package
            .as_file()
            .sync_all()
            .map_err(|error| error.to_string())?;
        plugin.sha256 = sha256(package.path())?;
        Ok(package)
    }

    #[test]
    fn dependencies_are_resolved_in_install_order_and_cycles_are_rejected() {
        let leaf = catalog_plugin("leaf", "1.0", &[]);
        let middle = catalog_plugin("middle", "1.0", &["leaf"]);
        let top = catalog_plugin("top", "1.0", &["middle"]);
        let catalog = vec![top.clone(), middle.clone(), leaf.clone()];
        let plan = install_plan(&top, &catalog, &[]).unwrap();
        assert_eq!(
            plan.iter()
                .map(|plugin| plugin.id.as_str())
                .collect::<Vec<_>>(),
            ["leaf", "middle", "top"]
        );

        let left = catalog_plugin("left", "1.0", &["right"]);
        let right = catalog_plugin("right", "1.0", &["left"]);
        assert!(install_plan(&left, &[left.clone(), right], &[]).is_err());
    }

    #[test]
    fn allowlist_is_backward_compatible_when_empty_and_strict_when_set() {
        let hash = "a".repeat(64);
        assert!(allowed_by_allowlist(&hash, &[]));
        assert!(allowed_by_allowlist(&hash, &[hash.to_ascii_uppercase()]));
        assert!(!allowed_by_allowlist(&hash, &["b".repeat(64)]));
    }

    #[test]
    fn trusted_key_text_normalizes_and_deduplicates_values() {
        let first = "ab".repeat(32);
        let second = "CD".repeat(32);
        let parsed = parse_trusted_public_keys(&format!(
            " {} , {second}\n{first} ",
            first.to_ascii_uppercase()
        ))
        .unwrap();

        assert_eq!(parsed, [first, second.to_ascii_lowercase()]);
    }

    #[test]
    fn trusted_key_text_rejects_invalid_values() {
        assert!(parse_trusted_public_keys("abc").is_err());
        assert!(parse_trusted_public_keys(&format!("{} invalid", "ab".repeat(32))).is_err());
    }

    #[test]
    fn trusted_key_text_rejects_more_than_the_supported_limit() {
        let keys = (0..=MAX_TRUSTED_PUBLIC_KEYS)
            .map(|value| format!("{value:064x}"))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(parse_trusted_public_keys(&keys).is_err());
    }

    fn ed25519_fixture(seed: u8, contents: &[u8]) -> (String, String) {
        let signing_key = SigningKey::from_bytes(&[seed; 32]);
        let public_key = signing_key.verifying_key().to_bytes();
        let signature = signing_key.sign(contents).to_bytes();
        (
            public_key
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            signature.iter().map(|byte| format!("{byte:02x}")).collect(),
        )
    }

    fn signed_plugin(
        contents: &[u8],
        signing_key: &str,
        signature: &str,
    ) -> Result<Plugin, String> {
        let mut value = serde_json::json!({
            "id": "signed",
            "name": "Signed",
            "version": "1.0.0",
            "type": "wdx",
            "url": "https://example.org/signed.wdx",
            "sha256": "a".repeat(64),
            "signing_key": signing_key,
            "signature": signature
        });
        value["sha256"] = serde_json::json!(format!("{:x}", Sha256::digest(contents)));
        plugin(serde_json::json!({ "plugins": [value] }))?
            .into_iter()
            .next()
            .ok_or_else(|| crate::tr!("В каталоге нет корректных WDX-плагинов.").into())
    }

    #[test]
    fn pinned_ed25519_key_accepts_signed_package() -> Result<(), String> {
        let contents = b"signed plugin package";
        let (key, signature) = ed25519_fixture(7, contents);
        let plugin = signed_plugin(contents, &key, &signature)?;

        verify_package_signature(&plugin, contents, &[key])
    }

    #[test]
    fn tampered_ed25519_package_is_rejected() -> Result<(), String> {
        let contents = b"signed plugin package";
        let (key, signature) = ed25519_fixture(7, contents);
        let plugin = signed_plugin(contents, &key, &signature)?;

        assert!(verify_package_signature(&plugin, b"tampered package", &[key]).is_err());
        Ok(())
    }

    #[test]
    fn ed25519_key_missing_from_pins_is_rejected() -> Result<(), String> {
        let contents = b"signed plugin package";
        let (key, signature) = ed25519_fixture(7, contents);
        let (other_key, _) = ed25519_fixture(8, contents);
        let plugin = signed_plugin(contents, &key, &signature)?;

        assert!(verify_package_signature(&plugin, contents, &[other_key]).is_err());
        Ok(())
    }

    #[test]
    fn pinned_keys_require_signed_packages() -> Result<(), String> {
        let contents = b"unsigned plugin package";
        let (key, _) = ed25519_fixture(7, contents);
        let plugin = catalog_plugin("unsigned", "1.0.0", &[]);

        assert!(verify_package_signature(&plugin, contents, &[key]).is_err());
        verify_package_signature(&plugin, contents, &[])
    }

    #[test]
    fn incomplete_signature_metadata_is_rejected_by_catalog_parser() {
        let incomplete = serde_json::json!({
            "plugins": [{
                "id": "signed",
                "name": "Signed",
                "version": "1.0.0",
                "type": "wdx",
                "url": "https://example.org/signed.wdx",
                "sha256": "a".repeat(64),
                "signature": "a".repeat(128)
            }]
        });

        assert!(plugin(incomplete).is_err());
    }

    #[test]
    fn invalid_signature_is_rejected_before_unpacking_or_creating_plugin_directory()
    -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let contents = b"plugin archive contents";
        let (key, signature) = ed25519_fixture(7, contents);
        let mut plugin = signed_plugin(contents, &key, &signature)?;
        plugin.signature = Some("0".repeat(128));
        let package = package_fixture(&mut plugin, contents)?;

        assert!(
            install_local_package_with_trust(&root, &plugin, "", &[], &[key], package.path())
                .is_err()
        );
        assert!(!root.join("signed").exists());
        assert!(!root.join(".backup-signed").exists());
        assert!(!registry_path(&root).exists());
        Ok(())
    }

    #[test]
    fn disabled_sources_are_not_sent_to_the_downloader() {
        let sources = [
            PluginSource::new("https://one.example/catalog.json", true),
            PluginSource::new("https://two.example/catalog.json", false),
            PluginSource::new("https://three.example/catalog.json", true),
        ];
        assert_eq!(
            enabled_source_urls(&sources),
            [
                "https://one.example/catalog.json",
                "https://three.example/catalog.json"
            ]
        );
    }

    #[test]
    fn plugin_version_precedence() {
        assert!(compare_versions("1.0.0-rc.2", "1.0.0-rc.10").is_lt());
        assert!(compare_versions("v1.0.0-rc.1", "1.0.0").is_lt());
        assert!(compare_versions("1.0.0", "1.0.0-rc.1").is_gt());
        assert!(compare_versions("1.0.0+a", "1.0.0+b").is_eq());
        assert!(compare_versions("v1.2", "1.2.0").is_eq());
    }

    #[test]
    fn registry_lock_serializes_mutations() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let first = lock_registry(root.path())?;
        assert!(lock_registry(root.path()).is_err());
        drop(first);
        assert!(lock_registry(root.path()).is_ok());
        Ok(())
    }

    #[test]
    fn update_status_compares_versions_and_hashes() {
        let current = catalog_plugin("exif", "1.2.0", &[]);
        let mut next = current.clone();
        next.version = "1.3.0".into();
        next.sha256 = "b".repeat(64);
        let installed = InstalledPlugin {
            id: current.id.clone(),
            name: current.name.clone(),
            version: current.version.clone(),
            source: "https://example.org/catalog.json".into(),
            sha256: current.sha256.clone(),
            entry: "exif.wdx".into(),
            plugin_type: PluginType::Wdx,
            dependencies: Vec::new(),
            enabled: true,
            installed_at: 1,
            previous: None,
        };
        assert_eq!(
            update_status(Some(&installed), &current),
            UpdateStatus::UpToDate
        );
        assert_eq!(
            update_status(Some(&installed), &next),
            UpdateStatus::Available
        );
        assert_eq!(update_status(None, &next), UpdateStatus::NotInstalled);
    }

    #[test]
    fn rollback_atomically_swaps_versions_and_updates_registry() -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let (current, backup, _) = managed_directories(&root, "exif");
        fs::create_dir(&current).map_err(|error| error.to_string())?;
        fs::create_dir(&backup).map_err(|error| error.to_string())?;
        fs::write(current.join("new.wdx"), b"new").map_err(|error| error.to_string())?;
        fs::write(backup.join("old.wdx"), b"old").map_err(|error| error.to_string())?;
        let registry = PluginRegistry {
            version: REGISTRY_VERSION,
            plugins: vec![InstalledPlugin {
                id: "exif".into(),
                name: "EXIF".into(),
                version: "2.0.0".into(),
                source: "https://example.org/catalog.json".into(),
                sha256: "b".repeat(64),
                entry: "new.wdx".into(),
                plugin_type: PluginType::Wdx,
                dependencies: Vec::new(),
                enabled: true,
                installed_at: 20,
                previous: Some(BackupVersion {
                    version: "1.0.0".into(),
                    sha256: "a".repeat(64),
                    entry: "old.wdx".into(),
                    plugin_type: PluginType::Wdx,
                    directory: ".backup-exif".into(),
                    installed_at: 10,
                    dependencies: Vec::new(),
                }),
            }],
        };
        save_registry(&root, &registry)?;
        let restored = rollback(&root, "exif")?;
        assert_eq!(restored, current.join("old.wdx"));
        assert!(backup.join("new.wdx").is_file());
        let registry = load_registry(&root)?;
        assert_eq!(registry.plugins[0].version, "1.0.0");
        assert_eq!(
            registry.plugins[0]
                .previous
                .as_ref()
                .map(|version| version.version.as_str()),
            Some("2.0.0")
        );
        Ok(())
    }

    #[test]
    fn local_package_install_records_manifest_and_file() -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let mut plugin = catalog_plugin("exif", "1.0.0", &[]);
        let package = package_fixture(&mut plugin, b"wdx-v1")?;

        let installed = install_local_package(&root, &plugin, "", &[], package.path())?;

        assert_eq!(installed, root.join("exif").join("exif.wdx"));
        assert_eq!(
            fs::read(&installed).map_err(|error| error.to_string())?,
            b"wdx-v1"
        );
        let registry = load_registry(&root)?;
        assert_eq!(registry.plugins.len(), 1);
        assert_eq!(registry.plugins[0].version, "1.0.0");
        assert_eq!(registry.plugins[0].entry, "exif.wdx");
        assert!(registry.plugins[0].enabled);
        Ok(())
    }

    #[test]
    fn local_package_rejects_hash_allowlist_and_missing_dependencies_without_side_effects()
    -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let mut plugin = catalog_plugin("exif", "1.0.0", &[]);
        let package = package_fixture(&mut plugin, b"wdx")?;

        assert!(
            install_local_package(&root, &plugin, "", &["b".repeat(64)], package.path()).is_err()
        );
        assert!(!root.join("exif").exists());

        let mut corrupt = plugin.clone();
        corrupt.sha256 = "b".repeat(64);
        assert!(install_local_package(&root, &corrupt, "", &[], package.path()).is_err());
        assert!(!root.join("exif").exists());

        let mut dependent = catalog_plugin("reader", "1.0.0", &["missing"]);
        dependent.sha256 = plugin.sha256.clone();
        assert!(install_local_package(&root, &dependent, "", &[], package.path()).is_err());
        assert!(!root.join("reader").exists());
        assert!(!registry_path(&root).exists());
        Ok(())
    }

    #[test]
    fn local_package_update_keeps_previous_version_and_can_be_rolled_back() -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let mut first = catalog_plugin("exif", "1.0.0", &[]);
        let old_package = package_fixture(&mut first, b"old")?;
        install_local_package(&root, &first, "", &[], old_package.path())?;

        let mut second = catalog_plugin("exif", "2.0.0", &[]);
        let new_package = package_fixture(&mut second, b"new")?;
        install_local_package(&root, &second, "", &[], new_package.path())?;
        assert_eq!(
            fs::read(root.join("exif").join("exif.wdx")).map_err(|error| error.to_string())?,
            b"new"
        );

        let restored = rollback(&root, "exif")?;
        assert_eq!(
            fs::read(restored).map_err(|error| error.to_string())?,
            b"old"
        );
        Ok(())
    }

    #[test]
    fn disabling_dependency_with_enabled_dependent_is_rejected() -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        fs::create_dir(root.join("leaf")).map_err(|error| error.to_string())?;
        fs::write(root.join("leaf/leaf.wdx"), b"leaf").map_err(|error| error.to_string())?;
        fs::create_dir(root.join("top")).map_err(|error| error.to_string())?;
        fs::write(root.join("top/top.wdx"), b"top").map_err(|error| error.to_string())?;
        let registry = PluginRegistry {
            version: REGISTRY_VERSION,
            plugins: vec![
                InstalledPlugin {
                    id: "leaf".into(),
                    name: "Leaf".into(),
                    version: "1.0.0".into(),
                    source: "https://example.org/catalog.json".into(),
                    sha256: "a".repeat(64),
                    entry: "leaf.wdx".into(),
                    plugin_type: PluginType::Wdx,
                    dependencies: Vec::new(),
                    enabled: true,
                    installed_at: 10,
                    previous: None,
                },
                InstalledPlugin {
                    id: "top".into(),
                    name: "Top".into(),
                    version: "1.0.0".into(),
                    source: "https://example.org/catalog.json".into(),
                    sha256: "b".repeat(64),
                    entry: "top.wdx".into(),
                    plugin_type: PluginType::Wdx,
                    dependencies: vec!["leaf".into()],
                    enabled: true,
                    installed_at: 20,
                    previous: None,
                },
            ],
        };
        save_registry(&root, &registry)?;

        let error = set_enabled(&root, "leaf", false).unwrap_err();

        assert!(error.contains("top"), "{error}");
        let registry = load_registry(&root)?;
        assert!(registry.plugins.iter().all(|plugin| plugin.enabled));
        Ok(())
    }

    #[test]
    fn removing_dependency_with_enabled_dependent_is_rejected_without_deleting_files()
    -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        fs::create_dir(root.join("leaf")).map_err(|error| error.to_string())?;
        fs::write(root.join("leaf/leaf.wdx"), b"leaf").map_err(|error| error.to_string())?;
        fs::create_dir(root.join("top")).map_err(|error| error.to_string())?;
        fs::write(root.join("top/top.wdx"), b"top").map_err(|error| error.to_string())?;
        let registry = PluginRegistry {
            version: REGISTRY_VERSION,
            plugins: vec![
                InstalledPlugin {
                    id: "leaf".into(),
                    name: "Leaf".into(),
                    version: "1.0.0".into(),
                    source: "https://example.org/catalog.json".into(),
                    sha256: "a".repeat(64),
                    entry: "leaf.wdx".into(),
                    plugin_type: PluginType::Wdx,
                    dependencies: Vec::new(),
                    enabled: true,
                    installed_at: 10,
                    previous: None,
                },
                InstalledPlugin {
                    id: "top".into(),
                    name: "Top".into(),
                    version: "1.0.0".into(),
                    source: "https://example.org/catalog.json".into(),
                    sha256: "b".repeat(64),
                    entry: "top.wdx".into(),
                    plugin_type: PluginType::Wdx,
                    dependencies: vec!["leaf".into()],
                    enabled: true,
                    installed_at: 20,
                    previous: None,
                },
            ],
        };
        save_registry(&root, &registry)?;

        let error = remove_installed(&root, "leaf").unwrap_err();

        assert!(error.contains("top"), "{error}");
        assert!(root.join("leaf/leaf.wdx").is_file());
        assert_eq!(load_registry(&root)?.plugins.len(), 2);
        Ok(())
    }

    #[test]
    fn rollback_restores_dependencies_from_the_previous_version() -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let mut leaf = catalog_plugin("leaf", "1.0.0", &[]);
        let leaf_package = package_fixture(&mut leaf, b"leaf")?;
        install_local_package(&root, &leaf, "", &[], leaf_package.path())?;

        let mut first = catalog_plugin("top", "1.0.0", &["leaf"]);
        let first_package = package_fixture(&mut first, b"top-v1")?;
        install_local_package(&root, &first, "", &[], first_package.path())?;

        let mut second = catalog_plugin("top", "2.0.0", &[]);
        let second_package = package_fixture(&mut second, b"top-v2")?;
        install_local_package(&root, &second, "", &[], second_package.path())?;

        rollback(&root, "top")?;

        let registry = load_registry(&root)?;
        let restored = registry
            .plugins
            .iter()
            .find(|plugin| plugin.id == "top")
            .ok_or_else(|| "top plugin missing".to_owned())?;
        assert_eq!(restored.version, "1.0.0");
        assert_eq!(restored.dependencies, ["leaf"]);
        Ok(())
    }

    #[test]
    fn rollback_requires_previous_dependencies_to_be_enabled_before_swapping_files()
    -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let mut leaf = catalog_plugin("leaf", "1.0.0", &[]);
        let leaf_package = package_fixture(&mut leaf, b"leaf")?;
        install_local_package(&root, &leaf, "", &[], leaf_package.path())?;

        let mut first = catalog_plugin("top", "1.0.0", &["leaf"]);
        let first_package = package_fixture(&mut first, b"top-v1")?;
        install_local_package(&root, &first, "", &[], first_package.path())?;

        let mut second = catalog_plugin("top", "2.0.0", &[]);
        let second_package = package_fixture(&mut second, b"top-v2")?;
        install_local_package(&root, &second, "", &[], second_package.path())?;
        set_enabled(&root, "leaf", false)?;

        assert!(rollback(&root, "top").is_err());

        assert_eq!(
            fs::read(root.join("top/top.wdx")).map_err(|error| error.to_string())?,
            b"top-v2"
        );
        let registry = load_registry(&root)?;
        let current = registry
            .plugins
            .iter()
            .find(|plugin| plugin.id == "top")
            .ok_or_else(|| "top plugin missing".to_owned())?;
        assert_eq!(current.version, "2.0.0");
        Ok(())
    }

    #[test]
    fn registry_save_failure_rolls_back_a_first_install() -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let mut plugin = catalog_plugin("exif", "1.0.0", &[]);
        let package = package_fixture(&mut plugin, b"wdx")?;

        let result =
            install_local_package_with_save(&root, &plugin, "", &[], package.path(), |_, _| {
                Err("registry write failed".into())
            });

        assert!(result.is_err());
        assert!(!root.join("exif").exists());
        assert!(!root.join(".backup-exif").exists());
        Ok(())
    }

    #[test]
    fn registry_save_failure_rolls_back_plugin_removal() -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        for (directory, file) in [
            ("exif", "exif.wdx"),
            (".backup-exif", "old.wdx"),
            (".rollback-exif", "pending.wdx"),
        ] {
            let directory = root.join(directory);
            fs::create_dir(&directory).map_err(|error| error.to_string())?;
            fs::write(directory.join(file), b"plugin").map_err(|error| error.to_string())?;
        }
        let registry = PluginRegistry {
            version: REGISTRY_VERSION,
            plugins: vec![InstalledPlugin {
                id: "exif".into(),
                name: "EXIF".into(),
                version: "1.0.0".into(),
                source: "https://example.org/catalog.json".into(),
                sha256: "a".repeat(64),
                entry: "exif.wdx".into(),
                plugin_type: PluginType::Wdx,
                dependencies: Vec::new(),
                enabled: true,
                installed_at: 10,
                previous: None,
            }],
        };
        save_registry(&root, &registry)?;

        let result =
            remove_installed_with_save(&root, "exif", |_, _| Err("registry write failed".into()));

        assert!(result.is_err());
        assert!(root.join("exif/exif.wdx").is_file());
        assert!(root.join(".backup-exif/old.wdx").is_file());
        assert!(root.join(".rollback-exif/pending.wdx").is_file());
        assert_eq!(load_registry(&root)?.plugins.len(), 1);
        assert!(
            fs::read_dir(&root)
                .map_err(|error| error.to_string())?
                .filter_map(Result::ok)
                .all(|entry| !entry.file_name().to_string_lossy().starts_with(".remove-"))
        );
        Ok(())
    }

    #[test]
    fn malformed_catalog_and_legacy_unmanaged_install_are_handled_safely() -> Result<(), String> {
        assert!(parse_catalog("{not-json").is_err());

        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let legacy = root.join("legacy");
        fs::create_dir(&legacy).map_err(|error| error.to_string())?;
        fs::write(legacy.join("legacy.wdx"), b"legacy").map_err(|error| error.to_string())?;
        assert!(!remove_installed(&root, "legacy")?);
        assert!(!legacy.exists());
        Ok(())
    }

    fn tar_header(name: &str, kind: u8, size: usize, link: &str) -> [u8; 512] {
        let mut header = [0_u8; 512];
        let copy = |field: &mut [u8], value: &[u8]| {
            let length = value.len().min(field.len());
            field[..length].copy_from_slice(&value[..length]);
        };
        copy(&mut header[..100], name.as_bytes());
        copy(&mut header[100..108], b"0000644\0");
        copy(&mut header[108..116], b"0000000\0");
        copy(&mut header[116..124], b"0000000\0");
        copy(&mut header[124..136], format!("{size:011o}\0").as_bytes());
        copy(&mut header[136..148], b"00000000000\0");
        header[148..156].fill(b' ');
        header[156] = kind;
        copy(&mut header[157..257], link.as_bytes());
        copy(&mut header[257..263], b"ustar\0");
        copy(&mut header[263..265], b"00");
        let checksum = header.iter().map(|byte| u64::from(*byte)).sum::<u64>();
        copy(
            &mut header[148..156],
            format!("{checksum:06o}\0 ").as_bytes(),
        );
        header
    }

    fn tar_fixture(entries: &[(&str, u8, &[u8], &str)]) -> Vec<u8> {
        let mut archive = Vec::new();
        for (name, kind, contents, link) in entries {
            archive.extend_from_slice(&tar_header(name, *kind, contents.len(), link));
            archive.extend_from_slice(contents);
            let remainder = (512 - contents.len() % 512) % 512;
            archive.resize(archive.len() + remainder, 0);
        }
        archive.resize(archive.len() + 1024, 0);
        archive
    }

    #[test]
    fn tar_plugin_archive_installs_normally() -> Result<(), String> {
        let root = tempfile::tempdir()
            .map_err(|error| error.to_string())?
            .keep();
        let mut plugin = catalog_plugin("exif", "1.0.0", &[]);
        plugin.url = "https://example.org/exif.tar".into();
        let contents = tar_fixture(&[("exif.wdx", b'0', b"plugin", "")]);
        let package = package_fixture(&mut plugin, &contents)?;
        install_local_package(&root, &plugin, "", &[], package.path())?;
        assert!(root.join("exif").join("exif.wdx").is_file());
        Ok(())
    }

    #[test]
    fn unsafe_plugin_archives_are_rejected_without_installing_anything() -> Result<(), String> {
        for contents in [
            tar_fixture(&[("exif.wdx", b'2', b"", "../../outside.wdx")]),
            tar_fixture(&[("../escape.wdx", b'0', b"plugin", "")]),
        ] {
            let root = tempfile::tempdir()
                .map_err(|error| error.to_string())?
                .keep();
            let mut plugin = catalog_plugin("exif", "1.0.0", &[]);
            plugin.url = "https://example.org/exif.tar".into();
            let package = package_fixture(&mut plugin, &contents)?;
            assert!(install_local_package(&root, &plugin, "", &[], package.path()).is_err());
            assert!(!root.join("exif").exists());
            assert!(!root.join(".backup-exif").exists());
            assert!(!registry_path(&root).exists());
        }
        Ok(())
    }
}
