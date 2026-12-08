use gtk::{gio, prelude::*};
use rustix::fs::{self as rx, AtFlags, Dir, Mode, OFlags, RenameFlags};
use std::{
    ffi::{CStr, OsStr, OsString},
    fs::{self, File, FileTimes, OpenOptions},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
};

use crate::locations::{Entry, Kind, Listing, Location};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    device: u64,
    inode: u64,
    changed: (i64, i64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DirectoryIdentity(u64, u64);

impl DirectoryIdentity {
    pub fn from_path(path: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            return Err(io::Error::other("Папка назначения изменилась."));
        }
        Ok(Self(metadata.dev(), metadata.ino()))
    }

    pub fn verify(self, path: &Path) -> io::Result<()> {
        if Self::from_path(path)? != self {
            return Err(io::Error::other("Папка назначения изменилась."));
        }
        Ok(())
    }
}

impl FileIdentity {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    pub fn from_path(path: &Path) -> io::Result<Self> {
        fs::symlink_metadata(path).map(|metadata| Self::from_metadata(&metadata))
    }

    pub fn verify(self, path: &Path) -> io::Result<()> {
        if Self::from_path(path)? != self {
            return Err(io::Error::other(
                "Объект изменился после чтения каталога. Выберите его заново.",
            ));
        }
        Ok(())
    }
}

pub fn display(value: &OsStr) -> String {
    use std::fmt::Write;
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

pub fn scan(path: &Path, show_hidden: bool) -> io::Result<Listing> {
    let path = path.canonicalize()?;
    let mut rows = Vec::new();
    let mut vanished = 0;
    for item in fs::read_dir(&path)? {
        let item = item?;
        let name = item.file_name();
        if !show_hidden && name.as_bytes().starts_with(b".") {
            continue;
        }
        let metadata = match fs::symlink_metadata(item.path()) {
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
                location: Location::Local(item.path()),
                name: label,
                kind,
                size: (kind == Kind::File).then_some(metadata.len()),
                modified: metadata.modified().ok(),
                identity: Some(FileIdentity::from_metadata(&metadata)),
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

pub fn make_dir(parent: &Path, name: &str) -> io::Result<()> {
    if name.trim().is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Введите одно имя папки, без символа /",
        ));
    }
    fs::create_dir(parent.join(name))
}

pub(crate) fn publish(source: &Path, destination: &Path) -> io::Result<()> {
    rx::renameat_with(
        rx::CWD,
        source,
        rx::CWD,
        destination,
        RenameFlags::NOREPLACE,
    )
    .map_err(Into::into)
}

fn destination_for(source: &Path, directory: &Path) -> io::Result<PathBuf> {
    let name = source.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    Ok(directory.join(name))
}

pub fn move_into(source: &Path, directory: &Path) -> io::Result<()> {
    let destination = destination_for(source, directory)?;
    if source == destination {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Исходная и целевая папки совпадают",
        ));
    }
    match publish(source, &destination) {
        Err(error) if error.raw_os_error() == Some(rustix::io::Errno::XDEV.raw_os_error()) => {
            Err(io::ErrorKind::CrossesDevices.into())
        }
        result => result,
    }
}

pub fn move_selected(
    source: &Path,
    directory: &Path,
    identity: FileIdentity,
) -> Result<(), String> {
    let error = match move_into(source, directory) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    if error.kind() != io::ErrorKind::CrossesDevices && !rename_unsupported(&error) {
        return Err(error.to_string());
    }
    if !fs::symlink_metadata(source)
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err(
            "Для этой папки или ссылки используйте копирование и отдельно проверьте результат."
                .into(),
        );
    }
    identity.verify(source).map_err(|error| error.to_string())?;
    copy_into(source, directory).map_err(|error| error.to_string())?;
    identity
        .verify(source)
        .map_err(|error| format!("Копия создана. Исходный файл оставлен на месте: {error}"))?;
    trash(source).map_err(|error| {
        format!("Копия создана. Не удалось отправить исходный файл в корзину: {error}")
    })
}

pub fn copy_into(source: &Path, directory: &Path) -> io::Result<()> {
    copy_with_progress(source, directory, &mut None)
}

pub type CopyProgress<'a> = dyn FnMut(&OsStr, u64, u64) + 'a;

#[derive(Clone, Copy)]
pub(crate) enum CopyChoice {
    Skip,
    Replace,
    KeepBoth,
    Cancel,
}

pub(crate) struct CopyConflict {
    pub destination: PathBuf,
    pub can_replace: bool,
}

pub fn copy_with_progress(
    source: &Path,
    directory: &Path,
    progress: &mut Option<&mut CopyProgress<'_>>,
) -> io::Result<()> {
    copy_interruptible(source, directory, progress, &|| false)
}

pub fn copy_interruptible(
    source: &Path,
    directory: &Path,
    progress: &mut Option<&mut CopyProgress<'_>>,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    let directory = directory.canonicalize()?;
    let destination = destination_for(source, &directory)?;
    // This check avoids unnecessary I/O; the final commit still enforces NOREPLACE atomically.
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let staging = stage_copy(source, &directory, progress, cancelled)?;
    check_cancel(cancelled)?;
    publish_copy(&staging.path().join("item"), &destination, publish)
}

pub(crate) fn copy_with_conflicts(
    source: &Path,
    directory: &Path,
    identity: DirectoryIdentity,
    progress: &mut Option<&mut CopyProgress<'_>>,
    cancelled: &dyn Fn() -> bool,
    resolve: &mut dyn FnMut(CopyConflict) -> CopyChoice,
) -> io::Result<bool> {
    identity.verify(directory)?;
    let directory = directory.canonicalize()?;
    identity.verify(&directory)?;
    let source_identity = FileIdentity::from_path(source)?;
    let mut destination = destination_for(source, &directory)?;
    let mut staging = None;
    let mut copy_number = 1;
    let mut keep_both = false;
    loop {
        check_cancel(cancelled)?;
        identity.verify(&directory)?;
        let destination_meta = match fs::symlink_metadata(&destination) {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let mut replacement = None;
        if let Some(meta) = destination_meta {
            if !keep_both {
                let source_meta = fs::symlink_metadata(source)?;
                let can_replace = source_meta.is_file()
                    && meta.is_file()
                    && (source_meta.dev(), source_meta.ino()) != (meta.dev(), meta.ino());
                match resolve(CopyConflict {
                    destination: destination.clone(),
                    can_replace,
                }) {
                    CopyChoice::Skip => return Ok(false),
                    CopyChoice::KeepBoth => keep_both = true,
                    CopyChoice::Replace if can_replace => {
                        replacement = Some(FileIdentity::from_metadata(&meta))
                    }
                    CopyChoice::Replace => {
                        return Err(io::Error::other(
                            "Заменять можно только разные обычные файлы.",
                        ));
                    }
                    CopyChoice::Cancel => return Err(io::ErrorKind::Interrupted.into()),
                }
            }
            if keep_both {
                destination = copy_name(source, &directory, copy_number)?;
                copy_number += 1;
                continue;
            }
        }
        let staged = match &staging {
            Some(staging) => staging,
            None => {
                source_identity.verify(source)?;
                staging.insert(stage_copy(source, &directory, progress, cancelled)?)
            }
        }
        .path()
        .join("item");
        check_cancel(cancelled)?;
        identity.verify(&directory)?;
        if let Some(replacement) = replacement {
            if !fs::symlink_metadata(&staged)?.is_file() {
                return Err(io::Error::other("Исходный файл изменился."));
            }
            replacement.verify(&destination)?;
            fs::rename(staged, destination)?;
            return Ok(true);
        }
        match publish_copy(&staged, &destination, publish) {
            Ok(()) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

fn copy_name(source: &Path, directory: &Path, number: usize) -> io::Result<PathBuf> {
    let stem = source.file_stem().ok_or(io::ErrorKind::InvalidInput)?;
    let suffix = format!(" (копия {number})");
    let limit = rx::statvfs(directory)?.f_namemax as usize;
    let stem_limit = limit
        .checked_sub(suffix.len())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let extension = source
        .extension()
        .filter(|extension| extension.len() < stem_limit);
    let stem_limit = stem_limit - extension.map_or(0, |extension| extension.len() + 1);
    let mut end = stem.len().min(stem_limit);
    if let Some(text) = stem.to_str() {
        while !text.is_char_boundary(end) {
            end -= 1;
        }
    }
    let mut name = OsString::from(OsStr::from_bytes(&stem.as_bytes()[..end]));
    name.push(suffix);
    if let Some(extension) = extension {
        name.push(".");
        name.push(extension);
    }
    Ok(directory.join(name))
}

fn stage_copy(
    source: &Path,
    directory: &Path,
    progress: &mut Option<&mut CopyProgress<'_>>,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<tempfile::TempDir> {
    let source_parent = rx::open(
        source.parent().ok_or(io::ErrorKind::InvalidInput)?,
        OFlags::PATH | OFlags::DIRECTORY,
        Mode::empty(),
    )?;
    let name = source.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let source_stat = rx::statat(&source_parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if rx::FileType::from_raw_mode(source_stat.st_mode) == rx::FileType::Directory {
        for ancestor in directory.ancestors() {
            let stat = rx::stat(ancestor)?;
            if (stat.st_dev, stat.st_ino) == (source_stat.st_dev, source_stat.st_ino) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Нельзя скопировать папку внутрь неё самой",
                ));
            }
        }
    }

    // Keep incomplete trees hidden, and only expose a completed copy via atomic rename.
    let staging = tempfile::Builder::new()
        .prefix(".ar4y-copy-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(directory)?;
    let staged = staging.path().join("item");
    let stat = rx::stat(staging.path())?;
    copy_entry(
        &source_parent,
        name,
        &staged,
        &mut vec![(stat.st_dev, stat.st_ino)],
        progress,
        cancelled,
    )?;
    Ok(staging)
}

fn check_cancel(cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::Error::other("Копирование отменено."))
    } else {
        Ok(())
    }
}

fn publish_copy(
    staged: &Path,
    destination: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let result = rename(staged, destination);
    if result.as_ref().is_err_and(rename_unsupported) && fs::symlink_metadata(staged)?.is_file() {
        // A hard link publishes the complete regular file without replacing an existing entry.
        return fs::hard_link(staged, destination);
    }
    result
}

fn rename_unsupported(error: &io::Error) -> bool {
    matches!(
        error
            .raw_os_error()
            .map(rustix::io::Errno::from_raw_os_error),
        Some(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP)
    )
}

fn copy_entry(
    parent: &rustix::fd::OwnedFd,
    name: &OsStr,
    destination: &Path,
    ancestors: &mut Vec<(u64, u64)>,
    progress: &mut Option<&mut CopyProgress<'_>>,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    check_cancel(cancelled)?;
    let stat = rx::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    match rx::FileType::from_raw_mode(stat.st_mode) {
        rx::FileType::Directory => {
            let fd = rx::openat(
                parent,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            let stat = rx::fstat(&fd)?;
            let id = (stat.st_dev, stat.st_ino);
            if ancestors.len() > 256 || ancestors.contains(&id) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Цикл или слишком глубокое дерево каталогов",
                ));
            }
            // Do not expose a private source directory through broader destination permissions.
            fs::DirBuilder::new().mode(0o700).create(destination)?;
            ancestors.push(id);
            for item in Dir::read_from(&fd)? {
                let item = item?;
                let name: &CStr = item.file_name();
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                let name = OsStr::from_bytes(name.to_bytes());
                copy_entry(
                    &fd,
                    name,
                    &destination.join(name),
                    ancestors,
                    progress,
                    cancelled,
                )?;
            }
            ancestors.pop();
            Ok(())
        }
        rx::FileType::Symlink => {
            let target = rx::readlinkat(parent, name, Vec::new())?;
            symlink(OsStr::from_bytes(target.as_bytes()), destination)
        }
        rx::FileType::RegularFile => {
            let fd = rx::openat(
                parent,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            let mut input = File::from(fd);
            let metadata = input.metadata()?;
            if !metadata.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Тип исходного файла изменился",
                ));
            }
            // The destination umask applies; ownership and set-id bits don't transfer.
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(metadata.permissions().mode() & 0o777)
                .open(destination)?;
            if let Some(update) = progress {
                let mut copied = 0;
                let total = metadata.len();
                update(name, copied, total);
                loop {
                    check_cancel(cancelled)?;
                    let chunk = io::copy(&mut (&mut input).take(4 * 1024 * 1024), &mut output)?;
                    if chunk == 0 {
                        break;
                    }
                    copied += chunk;
                    update(name, copied, total);
                }
            } else {
                io::copy(&mut input, &mut output)?;
            }
            if let Ok(modified) = metadata.modified() {
                match output.set_times(FileTimes::new().set_modified(modified)) {
                    // Some mounted volumes allow data writes but reject setting the timestamp.
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
                        ) => {}
                    result => result?,
                }
            }
            Ok(())
        }
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Специальные файлы не копируются",
        )),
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
                .ok_or_else(|| io::Error::other("Размер слишком велик."))?;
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
