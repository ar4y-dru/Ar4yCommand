use std::{
    collections::HashSet,
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use gtk::glib;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::files::FileIdentity;

const MAX_CATALOG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PACKAGE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SCAN_FILES: usize = 4096;
const MAX_PLUGIN_DEPTH: usize = 8;
const ALLOWED_EXTENSIONS: [&str; 3] = ["wdx", "so", "lua"];
pub const MAX_SOURCES: usize = 16;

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
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CatalogFile {
    Envelope { plugins: Vec<Plugin> },
    List(Vec<Plugin>),
}

impl Plugin {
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
        if self.plugin_type != "wdx" {
            return Err(crate::trf!(
                "Плагин «{}» имеет неподдерживаемый тип «{}». Поддерживаются только WDX.",
                self.name,
                self.plugin_type
            ));
        }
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
        if let Some(entry) = &self.entry {
            if sanitize_relative(entry).is_none() {
                return Err(crate::tr!("Плагин содержит недопустимый путь внутри архива.").into());
            }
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
        if let Some(entry) = &self.entry {
            if single_name(entry) && has_plugin_extension(Path::new(entry)) {
                return Ok(entry.to_owned());
            }
        }
        let path = self.url.split(['?', '#']).next().unwrap_or(&self.url);
        let name = Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| single_name(name) && has_plugin_extension(Path::new(name)))
            .ok_or_else(|| {
                crate::tr!(
                    "Не удалось определить имя файла плагина. Укажите поле entry в каталоге."
                )
                .to_owned()
            })?;
        Ok(name.to_owned())
    }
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

fn has_plugin_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| ALLOWED_EXTENSIONS.contains(&value.to_ascii_lowercase().as_str()))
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
        return Err(crate::tr!("В каталоге нет корректных WDX-плагинов.").into());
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
    collect_plugin_files(&directory, &directory, 0, &mut files)?;
    files.sort();
    Ok(files
        .into_iter()
        .next()
        .map(|relative| directory.join(relative)))
}

pub fn install(plugin: &Plugin) -> Result<PathBuf, String> {
    plugin.validate()?;
    let root = plugins_dir()?;
    let work = tempfile::Builder::new()
        .prefix(".download-")
        .tempdir_in(&root)
        .map_err(|error| {
            crate::trf!("Не удалось создать временную папку: {error}", error = error)
        })?;
    let package = work.path().join("package");
    download(&plugin.url, &package, MAX_PACKAGE_BYTES)?;
    let actual = sha256(&package)?;
    if !actual.eq_ignore_ascii_case(&plugin.sha256) {
        return Err(crate::trf!(
            "SHA-256 не совпадает. Ожидалось {expected}, получено {actual}. Установка отменена.",
            expected = plugin.sha256.to_lowercase(),
            actual = actual
        ));
    }

    let final_dir = root.join(&plugin.id);
    let final_relative = if plugin.is_archive() {
        let extracted = work.path().join("extracted");
        crate::archive::extract(
            &package,
            FileIdentity::from_path(&package).map_err(|error| {
                crate::trf!("Не удалось проверить архив: {error}", error = error)
            })?,
            &extracted,
        )
        .map_err(|error| {
            crate::trf!(
                "Не удалось безопасно распаковать плагин: {error}",
                error = error
            )
        })?;
        let relative = locate_plugin(&extracted, plugin)?;
        replace_directory(&extracted, &final_dir, &plugin.id)?;
        relative
    } else {
        let name = plugin.download_name()?;
        let staged = work.path().join("plugin");
        fs::create_dir(&staged).map_err(|error| {
            crate::trf!("Не удалось подготовить установку: {error}", error = error)
        })?;
        let destination = staged.join(&name);
        fs::copy(&package, &destination)
            .map_err(|error| crate::trf!("Не удалось сохранить плагин: {error}", error = error))?;
        replace_directory(&staged, &final_dir, &plugin.id)?;
        PathBuf::from(name)
    };
    let installed = final_dir.join(final_relative);
    if !installed.is_file()
        || fs::symlink_metadata(&installed).is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err(crate::tr!("После установки файл плагина не найден.").into());
    }
    Ok(installed)
}

fn locate_plugin(root: &Path, plugin: &Plugin) -> Result<PathBuf, String> {
    if let Some(entry) = &plugin.entry {
        let relative = sanitize_relative(entry)
            .ok_or_else(|| crate::tr!("Недопустимый путь плагина в каталоге.").to_owned())?;
        let candidate = root.join(&relative);
        if valid_plugin_file(&candidate) {
            return Ok(relative);
        }
        return Err(crate::trf!(
            "В архиве нет указанного файла плагина «{entry}».",
            entry = entry
        ));
    }
    let mut files = Vec::new();
    collect_plugin_files(root, root, 0, &mut files)?;
    files.sort();
    match files.len() {
        0 => Err(crate::tr!("В архиве не найден файл .wdx, .so или .lua.").into()),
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
            collect_plugin_files(root, &path, depth + 1, files)?;
        } else if metadata.is_file() && has_plugin_extension(&path) {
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

fn valid_plugin_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_file() && !metadata.file_type().is_symlink() && has_plugin_extension(path)
    })
}

fn replace_directory(source: &Path, destination: &Path, id: &str) -> Result<(), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| crate::tr!("У папки плагина нет родительской папки.").to_owned())?;
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let backup = parent.join(format!(".old-{id}-{}-{suffix}", std::process::id()));
    let had_old = match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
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
    if had_old {
        let _ = fs::remove_dir_all(backup);
    }
    Ok(())
}

pub fn remove_managed_files(path: &Path) -> Result<bool, String> {
    let root = plugins_dir()?;
    let Ok(relative) = path.strip_prefix(&root) else {
        return Ok(false);
    };
    let Some(Component::Normal(id)) = relative.components().next() else {
        return Ok(false);
    };
    let directory = root.join(id);
    if directory == root {
        return Err(crate::tr!("Не удалось определить папку плагина.").into());
    }
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(&directory).map_err(|error| {
                crate::trf!("Не удалось удалить файлы плагина: {error}", error = error)
            })?;
            Ok(true)
        }
        Ok(_) => Err(crate::tr!("Папка плагина имеет недопустимый тип.").into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(crate::trf!(
            "Не удалось проверить папку плагина: {error}",
            error = error
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
