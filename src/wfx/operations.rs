use std::{
    collections::HashMap,
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::{Duration, UNIX_EPOCH},
};

use super::{Client, Operation, Reply, WfxEntry};
use crate::{
    files::{self, DirectoryIdentity, FileIdentity},
    locations::{self, Entry, Kind, Location, WfxLocation},
};

const MAX_DEPTH: usize = 64;
const VIEW_LIMIT: u64 = 256 * 1024 * 1024;

#[derive(Clone)]
pub enum Action {
    CopyTo(WfxLocation),
    Download(PathBuf, DirectoryIdentity),
    Move(WfxLocation),
    Rename(String),
    Mkdir,
    Remove,
}

pub struct Job {
    pub client: Client,
    pub action: Action,
    // Keep the metadata shown to the user until the worker re-reads the item.
    pub selected: HashMap<WfxLocation, Entry>,
}

pub enum Opened {
    Refresh,
    Navigate(WfxLocation),
    View,
}

fn unsupported() -> String {
    crate::tr!("Плагин WFX не поддерживает эту операцию.").into()
}

fn incomplete() -> String {
    crate::tr!("Список WFX неполный. Операция остановлена.").into()
}

fn changed() -> String {
    crate::tr!("Объект изменился после чтения каталога. Выберите его заново.").into()
}

fn invalid() -> String {
    crate::tr!("Укажите допустимое имя файла или папки.").into()
}

fn message(error: io::Error) -> String {
    error.to_string()
}

fn child(parent: &WfxLocation, name: &str) -> Result<WfxLocation, String> {
    parent.child(name).ok_or_else(invalid)
}

fn ensure_separate(source: &WfxLocation, target: &WfxLocation) -> Result<(), String> {
    if source.plugin == target.plugin && Path::new(&target.path).starts_with(&source.path) {
        return Err(crate::tr!("Нельзя копировать или перемещать папку в саму себя.").into());
    }
    Ok(())
}

fn kind(item: &WfxEntry) -> Kind {
    if item.is_special {
        Kind::Other
    } else if item.is_link {
        Kind::Link
    } else if item.is_dir {
        Kind::Directory
    } else {
        Kind::File
    }
}

fn modified(item: &WfxEntry) -> Option<std::time::SystemTime> {
    item.modified
        .and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)))
}

impl Client {
    pub fn scan(
        &self,
        mut location: WfxLocation,
        hidden: bool,
    ) -> Result<locations::Listing, String> {
        let listing = self.list(&location)?;
        location.capabilities = listing.capabilities;
        let mut entries = Vec::with_capacity(listing.entries.len());
        for item in listing.entries {
            if !hidden && (item.hidden || item.name.starts_with('.')) {
                continue;
            }
            let destination = child(&location, &item.name)?;
            entries.push(Entry {
                location: Location::Wfx(destination),
                name: files::display(OsStr::new(&item.name)),
                kind: kind(&item),
                size: item.size,
                modified: modified(&item),
                identity: None,
                remote_identity: None,
                label: None,
            });
        }
        entries
            .sort_by_cached_key(|entry| (entry.kind != Kind::Directory, entry.name.to_lowercase()));
        Ok(locations::Listing {
            location: Location::Wfx(location),
            entries,
            vanished: usize::from(listing.truncated),
        })
    }

    fn complete(&self, location: &WfxLocation) -> Result<Vec<WfxEntry>, String> {
        let listing = self.list(location)?;
        if listing.truncated {
            return Err(incomplete());
        }
        Ok(listing.entries)
    }

    fn verify(&self, entry: &Entry) -> Result<WfxEntry, String> {
        let location = entry.location.wfx().ok_or_else(invalid)?;
        let parent = location.parent().ok_or_else(invalid)?;
        let name = location.path.rsplit('/').next().ok_or_else(invalid)?;
        self.complete(&parent)?
            .into_iter()
            .find(|item| {
                item.name == name
                    && kind(item) == entry.kind
                    && item.size == entry.size
                    && modified(item) == entry.modified
            })
            .ok_or_else(changed)
    }

    fn vacant(&self, destination: &WfxLocation) -> Result<(), String> {
        let parent = destination.parent().ok_or_else(invalid)?;
        let name = destination.path.rsplit('/').next().ok_or_else(invalid)?;
        if self.complete(&parent)?.iter().any(|e| e.name == name) {
            return Err(files::occupied_error(Path::new(name)).to_string());
        }
        Ok(())
    }

    fn done(&self, at: &WfxLocation, op: Operation) -> Result<(), String> {
        if matches!(self.call(at, op)?, Reply::Done) {
            Ok(())
        } else {
            Err(unsupported())
        }
    }

    pub fn open(&self, entry: &Entry) -> Result<Opened, String> {
        let location = entry.location.wfx().ok_or_else(invalid)?;
        self.verify(entry)?;
        match self.call(location, Operation::Open)? {
            Reply::Done => Ok(Opened::Refresh),
            Reply::View => Ok(Opened::View),
            Reply::Navigate(path) => {
                let base = location.parent().ok_or_else(invalid)?;
                let path = path.replace('\\', "/");
                if path.is_empty() || path.contains("://") {
                    return Err(invalid());
                }
                Ok(Opened::Navigate(base.resolve(&path).ok_or_else(invalid)?))
            }
            _ => Err(unsupported()),
        }
    }

    fn get(&self, source: &WfxLocation, item: WfxEntry, destination: &Path) -> Result<(), String> {
        if kind(&item) != Kind::File {
            return Err(unsupported());
        }
        let expected = item.size;
        self.percent.store(-1, Ordering::Relaxed);
        self.done(
            source,
            Operation::Get {
                local: destination.into(),
                entry: item,
            },
        )?;
        let metadata = fs::symlink_metadata(destination).map_err(message)?;
        if !metadata.is_file() || expected.is_some_and(|size| size != metadata.len()) {
            return Err(crate::tr!(
                "Размер или тип полученного файла WFX не совпадает с исходным."
            )
            .into());
        }
        self.check()
    }

    pub fn preview(&self, entry: &Entry) -> Result<crate::preview::Document, String> {
        let location = entry.location.wfx().ok_or_else(invalid)?;
        let item = self.verify(entry)?;
        if item.size.is_none_or(|size| size > VIEW_LIMIT) {
            return Err(crate::tr!("Размер файла WFX неизвестен или превышает 256 МиБ. Для просмотра скопируйте файл в локальную папку.").into());
        }
        let directory = tempfile::Builder::new()
            .prefix(".ar4y-view-")
            .tempdir()
            .map_err(message)?;
        let path = directory.path().join(&item.name);
        self.get(location, item, &path)?;
        let identity = FileIdentity::from_path(&path).map_err(message)?;
        Ok(crate::preview::Document {
            path,
            identity,
            temporary: Some(directory),
        })
    }

    fn download(
        &self,
        source: &WfxLocation,
        item: WfxEntry,
        destination: &Path,
        depth: usize,
    ) -> Result<(), String> {
        self.check()?;
        if depth > MAX_DEPTH {
            return Err(incomplete());
        }
        if !item.is_dir {
            return self.get(source, item, destination);
        }
        fs::create_dir(destination).map_err(message)?;
        for entry in self.complete(source)? {
            let at = child(source, &entry.name)?;
            let target = destination.join(&entry.name);
            self.download(&at, entry, &target, depth + 1)?;
        }
        Ok(())
    }

    fn upload(
        &self,
        source: &Path,
        expected: FileIdentity,
        destination: &WfxLocation,
        depth: usize,
    ) -> Result<(), String> {
        self.check()?;
        if depth > MAX_DEPTH {
            return Err(incomplete());
        }
        let metadata = fs::symlink_metadata(source).map_err(message)?;
        if FileIdentity::from_metadata(&metadata) != expected {
            return Err(changed());
        }
        if metadata.is_dir() {
            let entries = fs::read_dir(source).map_err(message)?;
            self.done(destination, Operation::Mkdir)?;
            for entry in entries {
                let entry = entry.map_err(message)?;
                let target = child(destination, entry.file_name().to_str().ok_or_else(invalid)?)?;
                let identity = FileIdentity::from_path(&entry.path()).map_err(message)?;
                expected.verify(source).map_err(message)?;
                self.upload(&entry.path(), identity, &target, depth + 1)?;
            }
            return expected.verify(source).map_err(message);
        }
        if !metadata.is_file() {
            return Err(unsupported());
        }
        // Only give the module a private copy of a verified regular file.
        // A replacement of the original path cannot redirect FsPutFile.
        let mut file = crate::file_commands::regular(source).map_err(message)?;
        if FileIdentity::from_metadata(&file.metadata().map_err(message)?) != expected {
            return Err(changed());
        }
        let temp = tempfile::Builder::new()
            .prefix(".ar4y-put-")
            .tempdir()
            .map_err(message)?;
        let local = temp.path().join(source.file_name().ok_or_else(invalid)?);
        let mut out = fs::File::create_new(&local).map_err(message)?;
        let mut buf = vec![0; 128 * 1024];
        loop {
            self.check()?;
            let amount = file.read(&mut buf).map_err(message)?;
            if amount == 0 {
                break;
            }
            out.write_all(&buf[..amount]).map_err(message)?;
        }
        drop(out);
        expected.verify(source).map_err(message)?;
        self.percent.store(-1, Ordering::Relaxed);
        self.done(destination, Operation::Put { local })
    }

    fn copy_virtual(
        &self,
        source: &WfxLocation,
        item: WfxEntry,
        destination: &WfxLocation,
        depth: usize,
    ) -> Result<(), String> {
        self.check()?;
        if depth > MAX_DEPTH {
            return Err(incomplete());
        }
        if item.is_dir {
            let entries = self.complete(source)?;
            self.done(destination, Operation::Mkdir)?;
            for entry in entries {
                let from = child(source, &entry.name)?;
                let to = child(destination, &entry.name)?;
                self.copy_virtual(&from, entry, &to, depth + 1)?;
            }
            Ok(())
        } else {
            // Some modules implement FsRenMovFile as an unconditional move,
            // even with Move=FALSE. A copy must never change its source.
            let temp = tempfile::Builder::new()
                .prefix(".ar4y-wfx-")
                .tempdir()
                .map_err(message)?;
            let local = temp.path().join(&item.name);
            self.get(source, item, &local)?;
            self.percent.store(-1, Ordering::Relaxed);
            self.done(destination, Operation::Put { local })
        }
    }
}

impl Job {
    pub fn description(&self) -> String {
        let label = match self.action {
            Action::CopyTo(_) | Action::Download(..) => crate::tr!("Копировать"),
            Action::Move(_) => crate::tr!("Переместить"),
            Action::Rename(_) => crate::tr!("Переименовать"),
            Action::Mkdir => crate::tr!("Новая папка"),
            Action::Remove => crate::tr!("Удалить без корзины"),
        };
        format!("WFX · {label}")
    }

    pub fn run(&self, source: &Location, identity: Option<FileIdentity>) -> Result<(), String> {
        let client = &self.client;
        client.check()?;
        if let (Location::Local(path), Action::CopyTo(parent)) = (source, &self.action) {
            let name = path
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or_else(invalid)?;
            let target = child(parent, name)?;
            client.vacant(&target)?;
            return client.upload(path, identity.ok_or_else(changed)?, &target, 0);
        }
        let at = source.wfx().ok_or_else(unsupported)?;
        if matches!(self.action, Action::Mkdir) {
            client.vacant(at)?;
            return client.done(at, Operation::Mkdir);
        }
        let item = client.verify(self.selected.get(at).ok_or_else(changed)?)?;
        if !matches!(kind(&item), Kind::File | Kind::Directory) {
            return Err(unsupported());
        }
        match &self.action {
            Action::Download(directory, expected) => {
                expected.verify(directory).map_err(message)?;
                let destination = directory.join(&item.name);
                if fs::symlink_metadata(&destination).is_ok() {
                    return Err(files::occupied_error(&destination).to_string());
                }
                let stage = tempfile::Builder::new()
                    .prefix(".ar4y-wfx-")
                    .tempdir_in(directory)
                    .map_err(message)?;
                let temporary = stage.path().join(&item.name);
                client.download(at, item, &temporary, 0)?;
                client.check()?;
                expected.verify(directory).map_err(message)?;
                files::publish_copy(&temporary, &destination, files::publish).map_err(message)
            }
            Action::CopyTo(parent) => {
                let to = child(parent, &item.name)?;
                ensure_separate(at, &to)?;
                client.vacant(&to)?;
                client.copy_virtual(at, item, &to, 0)
            }
            Action::Move(_) | Action::Rename(_) => {
                let to = match &self.action {
                    Action::Move(parent) if at.plugin == parent.plugin => {
                        child(parent, &item.name)?
                    }
                    Action::Rename(name) => child(&at.parent().ok_or_else(invalid)?, name)?,
                    _ => return Err(unsupported()),
                };
                ensure_separate(at, &to)?;
                client.vacant(&to)?;
                client.done(
                    at,
                    Operation::Rename {
                        target: to.path,
                        entry: item,
                    },
                )
            }
            Action::Remove => {
                // FsRemoveDir should only receive an explicitly selected empty
                // directory. Do not let a plugin recursively erase hidden items.
                if item.is_dir && !client.complete(at)?.is_empty() {
                    return Err(crate::tr!("Через WFX можно удалить только пустую папку.").into());
                }
                client.done(
                    at,
                    Operation::Remove {
                        directory: item.is_dir,
                    },
                )
            }
            Action::Mkdir => unreachable!(),
        }
    }
}
