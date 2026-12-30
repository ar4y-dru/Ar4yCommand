use gtk::{gio, prelude::*};
use rustix::fs::{self as rx, AtFlags};
use std::{
    ffi::OsStr,
    fs, io,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
};

use crate::locations::{Entry, Kind, Listing, Location};

mod metadata;
mod transfer;

#[cfg(test)]
use metadata::label_errno;
pub(crate) use metadata::read_label_path;
pub use metadata::{
    COMMENT_LIMIT, normalize_label, read_comment, read_label, write_comment, write_label,
};
#[cfg(test)]
pub(crate) use transfer::copy_with_conflicts;
#[cfg(test)]
pub use transfer::move_selected;
pub(crate) use transfer::{
    CopyChoice, CopyConflict, CopyIntent, CopyOutcome, CopyProgress, CopyRecord, MoveRecord,
    StageRecorder, TransferControl, copy_name, copy_with_conflicts_recorded,
    move_selected_recorded, publish, publish_copy, staging_dir, verify_copied_file,
};
#[cfg(test)]
use transfer::{copy_staged, move_into, verify_bytes};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    device: u64,
    inode: u64,
    changed: (i64, i64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DirectoryIdentity(u64, u64);

impl DirectoryIdentity {
    pub(crate) fn record(self) -> (u64, u64) {
        (self.0, self.1)
    }

    pub(crate) fn from_record((device, inode): (u64, u64)) -> Self {
        Self(device, inode)
    }

    pub fn from_path(path: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            return Err(io::Error::other(crate::tr!("Папка назначения изменилась.")));
        }
        Ok(Self(metadata.dev(), metadata.ino()))
    }

    pub(crate) fn verify_fd(self, fd: impl AsFd) -> io::Result<()> {
        let stat = rx::fstat(fd)?;
        if Self(stat.st_dev, stat.st_ino) != self {
            return Err(io::Error::other(crate::tr!("Папка назначения изменилась.")));
        }
        Ok(())
    }

    pub fn verify(self, path: &Path) -> io::Result<()> {
        if Self::from_path(path)? != self {
            return Err(io::Error::other(crate::tr!("Папка назначения изменилась.")));
        }
        Ok(())
    }
}

impl FileIdentity {
    pub(crate) fn record(self) -> (u64, u64, i64, i64) {
        (self.device, self.inode, self.changed.0, self.changed.1)
    }

    pub(crate) fn from_record((device, inode, seconds, nanos): (u64, u64, i64, i64)) -> Self {
        Self {
            device,
            inode,
            changed: (seconds, nanos),
        }
    }

    pub(crate) fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    pub fn from_path(path: &Path) -> io::Result<Self> {
        fs::symlink_metadata(path).map(|metadata| Self::from_metadata(&metadata))
    }

    pub(crate) fn at(directory: impl AsFd, name: &OsStr) -> io::Result<Self> {
        let stat = rx::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(Self {
            device: stat.st_dev,
            inode: stat.st_ino,
            changed: (stat.st_ctime, stat.st_ctime_nsec as i64),
        })
    }

    pub fn verify(self, path: &Path) -> io::Result<()> {
        if Self::from_path(path)? != self {
            return Err(io::Error::other(crate::tr!(
                "Объект изменился после чтения каталога. Выберите его заново."
            )));
        }
        Ok(())
    }
}

pub fn display(value: &OsStr) -> String {
    use std::fmt::Write;
    if let Some(text) = value.to_str().filter(|text| {
        text.bytes()
            .all(|byte| matches!(byte, b' '..=b'~') && byte != b'\\')
    }) {
        return text.to_owned();
    }
    let mut label = String::new();
    for chunk in value.as_bytes().utf8_chunks() {
        for c in chunk.valid().chars() {
            // Keep controls and bidi overrides from changing how names are rendered.
            if c == '\\'
                || c.is_control()
                || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                label.extend(c.escape_default());
            } else {
                label.push(c);
            }
        }
        for b in chunk.invalid() {
            let _ = write!(label, "\\x{b:02x}");
        }
    }
    label
}

pub(crate) fn open_directory_nofollow(
    path: &Path,
    identity: DirectoryIdentity,
) -> io::Result<OwnedFd> {
    let fd = rx::open(
        path,
        rx::OFlags::PATH | rx::OFlags::DIRECTORY | rx::OFlags::NOFOLLOW | rx::OFlags::CLOEXEC,
        rx::Mode::empty(),
    )?;
    identity.verify_fd(&fd)?;
    Ok(fd)
}

pub(crate) fn changed_error(path: &Path) -> io::Error {
    io::Error::other(crate::trf!(
        "Объект «{}» изменился или больше недоступен.",
        display(path.as_os_str())
    ))
}

pub(crate) fn occupied_error(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        crate::trf!("Имя уже занято: {}", display(path.as_os_str())),
    )
}

pub fn scan(path: &Path, show_hidden: bool) -> io::Result<Listing> {
    scan_within(path, show_hidden, None)
}

pub fn scan_within(path: &Path, show_hidden: bool, anchor: Option<&Path>) -> io::Result<Listing> {
    let path = path.canonicalize()?;
    if anchor.is_some_and(|root| !path.starts_with(root)) {
        return Err(io::Error::other(crate::tr!(
            "Ссылка ведёт за пределы связанной папки."
        )));
    }
    let mut rows = Vec::new();
    let mut vanished = 0;
    for item in fs::read_dir(&path)? {
        let item = item?;
        let name = item.file_name();
        if !show_hidden && name.as_bytes().starts_with(b".") {
            continue;
        }
        let item_path = item.path();
        let metadata = match fs::symlink_metadata(&item_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                vanished += 1;
                continue;
            }
            Err(error) => return Err(error),
        };
        let ty = metadata.file_type();
        let kind = if ty.is_dir() {
            Kind::Directory
        } else if ty.is_file() {
            Kind::File
        } else if ty.is_symlink() {
            Kind::Link
        } else {
            Kind::Other
        };
        let label = display(&name);
        let sort_key = label.to_lowercase();
        rows.push((
            sort_key,
            Entry {
                label: read_label_path(&item_path),
                location: Location::Local(item_path),
                name: label,
                kind,
                size: (kind == Kind::File).then_some(metadata.len()),
                modified: metadata.modified().ok(),
                identity: Some(FileIdentity::from_metadata(&metadata)),
                remote_identity: None,
            },
        ));
    }
    rows.sort_unstable_by(|(ka, a), (kb, b)| {
        (a.kind != Kind::Directory)
            .cmp(&(b.kind != Kind::Directory))
            .then_with(|| ka.cmp(kb))
            .then_with(|| a.location.local_path().cmp(&b.location.local_path()))
    });
    Ok(Listing {
        location: Location::Local(path),
        entries: rows.into_iter().map(|(_, row)| row).collect(),
        vanished,
    })
}

pub fn scan_results(results: std::sync::Arc<crate::locations::SearchResults>) -> Listing {
    let mut entries = Vec::with_capacity(results.paths.len());
    let mut vanished = 0;
    for path in &results.paths {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            vanished += 1;
            continue;
        };
        let kind = if metadata.is_dir() {
            Kind::Directory
        } else if metadata.is_file() {
            Kind::File
        } else if metadata.is_symlink() {
            Kind::Link
        } else {
            Kind::Other
        };
        entries.push(Entry {
            location: Location::Local(path.clone()),
            name: display(path.strip_prefix(&results.root).unwrap_or(path).as_os_str()),
            kind,
            size: (kind == Kind::File).then_some(metadata.len()),
            modified: metadata.modified().ok(),
            identity: Some(FileIdentity::from_metadata(&metadata)),
            remote_identity: None,
            label: read_label_path(path),
        });
    }
    Listing {
        location: Location::Results(results),
        entries,
        vanished,
    }
}

fn valid_dir_name(name: &str) -> io::Result<()> {
    if name.trim().is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            crate::tr!("Введите одно имя папки, без символа /"),
        ));
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct DirectoryRecord {
    parent: PathBuf,
    path: PathBuf,
    parent_identity: DirectoryIdentity,
    identity: DirectoryIdentity,
}

pub(crate) fn make_dir_recorded(parent: &Path, name: &str) -> io::Result<DirectoryRecord> {
    valid_dir_name(name)?;
    let parent_identity = DirectoryIdentity::from_path(parent)?;
    let path = parent.join(name);
    fs::create_dir(&path)?;
    let identity = DirectoryIdentity::from_path(&path)?;
    Ok(DirectoryRecord {
        parent: parent.to_owned(),
        path,
        parent_identity,
        identity,
    })
}

#[cfg(test)]
pub fn make_dir(parent: &Path, name: &str) -> io::Result<()> {
    make_dir_recorded(parent, name).map(drop)
}

impl DirectoryRecord {
    pub(crate) fn check_removal(&self) -> io::Result<()> {
        self.parent_identity.verify(&self.parent)?;
        if DirectoryIdentity::from_path(&self.path)? != self.identity {
            return Err(io::Error::other(crate::tr!(
                "Папка изменилась или больше недоступна."
            )));
        }
        if fs::read_dir(&self.path)?.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::DirectoryNotEmpty,
                crate::tr!("Нельзя отменить создание непустой папки."),
            ));
        }
        Ok(())
    }

    pub(crate) fn remove(&self) -> io::Result<()> {
        self.check_removal()?;
        fs::remove_dir(&self.path)
    }

    pub(crate) fn check_recreation(&self) -> io::Result<()> {
        self.parent_identity.verify(&self.parent)?;
        match fs::symlink_metadata(&self.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                crate::trf!("Имя уже занято: {}", display(self.path.as_os_str())),
            )),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn recreate(&self) -> io::Result<Self> {
        self.check_recreation()?;
        fs::create_dir(&self.path)?;
        Ok(Self {
            parent: self.parent.clone(),
            path: self.path.clone(),
            parent_identity: self.parent_identity,
            identity: DirectoryIdentity::from_path(&self.path)?,
        })
    }
}

pub fn trash(path: &Path) -> Result<(), gtk::glib::Error> {
    gio::File::for_path(path).trash(gio::Cancellable::NONE)
}

pub(crate) fn tree_size(paths: &[PathBuf]) -> io::Result<u64> {
    let mut total = 0u64;
    let mut pending = paths.to_vec();
    let mut visited = std::collections::HashSet::new();
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_file() {
            total = total
                .checked_add(metadata.len())
                .ok_or_else(|| io::Error::other(crate::tr!("Размер слишком велик.")))?;
        } else if metadata.is_dir() && visited.insert((metadata.dev(), metadata.ino())) {
            for entry in fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests;
