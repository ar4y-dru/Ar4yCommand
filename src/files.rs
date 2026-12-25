use gtk::{gio, prelude::*};
use rustix::fs::{self as rx, AtFlags, Dir, Mode, OFlags, RenameFlags};
use std::{
    collections::HashMap,
    ffi::{CStr, OsStr, OsString},
    fs::{self, File, FileTimes, OpenOptions},
    io::{self, Read},
    os::{
        fd::AsFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
        },
    },
    path::{Path, PathBuf},
};

use crate::locations::{Entry, Kind, Listing, Location};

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
                location: Location::Local(item_path),
                name: label,
                kind,
                size: (kind == Kind::File).then_some(metadata.len()),
                modified: metadata.modified().ok(),
                identity: Some(FileIdentity::from_metadata(&metadata)),
                remote_identity: None,
                label: read_label_path(&item.path()),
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

pub fn make_dir(parent: &Path, name: &str) -> io::Result<()> {
    if name.trim().is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            crate::tr!("Введите одно имя папки, без символа /"),
        ));
    }
    fs::create_dir(parent.join(name))
}

pub const COMMENT_LIMIT: usize = 4096;
const COMMENT: &str = "user.ar4ycommander.comment";
pub const LABEL_LIMIT: usize = 7;
const LABEL: &str = "user.ar4ycommander.label";

fn comment_file(path: &Path, identity: FileIdentity) -> io::Result<File> {
    identity.verify(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(io::Error::other(crate::tr!(
            "Комментарии доступны для файлов и папок."
        )));
    }
    let fd = rx::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = File::from(fd);
    if FileIdentity::from_metadata(&file.metadata()?) != identity {
        return Err(io::Error::other(crate::tr!(
            "Объект изменился. Выберите его заново."
        )));
    }
    Ok(file)
}

pub fn read_comment(path: &Path, identity: FileIdentity) -> io::Result<String> {
    let file = comment_file(path, identity)?;
    let mut bytes = [0; COMMENT_LIMIT];
    match rx::fgetxattr(file, COMMENT, &mut bytes[..]) {
        Ok(size) => String::from_utf8(bytes[..size].to_vec()).map_err(io::Error::other),
        Err(rustix::io::Errno::NODATA) => Ok(String::new()),
        Err(error) => Err(error.into()),
    }
}

pub fn write_comment(path: &Path, identity: FileIdentity, text: &str) -> io::Result<()> {
    if text.len() > COMMENT_LIMIT {
        return Err(io::Error::other(crate::tr!(
            "Комментарий превышает 4096 байт."
        )));
    }
    let file = comment_file(path, identity)?;
    if text.is_empty() {
        match rx::fremovexattr(file, COMMENT) {
            Ok(()) | Err(rustix::io::Errno::NODATA) => Ok(()),
            Err(error) => Err(error.into()),
        }
    } else {
        rx::fsetxattr(file, COMMENT, text.as_bytes(), rx::XattrFlags::empty())?;
        Ok(())
    }
}

fn copy_comment(source: impl AsFd, destination: impl AsFd) {
    let mut bytes = [0; COMMENT_LIMIT];
    if let Ok(size) = rx::fgetxattr(source, COMMENT, &mut bytes[..]) {
        // Copy only our own attribute. Filesystems without xattrs can still copy the data.
        let _ = rx::fsetxattr(
            destination,
            COMMENT,
            &bytes[..size],
            rx::XattrFlags::empty(),
        );
    }
}

/// Accepts `#RRGGBB` (and the convenient `RRGGBB` spelling) and returns the
/// canonical upper-case representation stored in the extended attribute.
pub fn normalize_label(value: &str) -> Option<String> {
    let value = value.trim();
    let hex = value.strip_prefix('#').unwrap_or(value);
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("#{}", hex.to_ascii_uppercase()))
}

fn label_errno(error: rustix::io::Errno) -> io::Error {
    if matches!(
        error,
        rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS
    ) {
        io::Error::new(
            io::ErrorKind::Unsupported,
            crate::tr!("Файловая система не поддерживает цветовые метки."),
        )
    } else {
        error.into()
    }
}

pub fn read_label(path: &Path, identity: FileIdentity) -> io::Result<Option<String>> {
    let file = comment_file(path, identity)?;
    let mut bytes = [0; LABEL_LIMIT];
    match rx::fgetxattr(file, LABEL, &mut bytes[..]) {
        Ok(size) => Ok(std::str::from_utf8(&bytes[..size])
            .ok()
            .and_then(normalize_label)),
        Err(
            rustix::io::Errno::NODATA | rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS,
        ) => Ok(None),
        Err(error) => Err(label_errno(error)),
    }
}

pub(crate) fn read_label_path(path: &Path) -> Option<String> {
    let mut bytes = [0; LABEL_LIMIT];
    let size = rx::lgetxattr(path, LABEL, &mut bytes[..]).ok()?;
    std::str::from_utf8(&bytes[..size])
        .ok()
        .and_then(normalize_label)
}

pub fn write_label(path: &Path, identity: FileIdentity, color: &str) -> io::Result<()> {
    let label = if color.trim().is_empty() {
        None
    } else {
        Some(normalize_label(color).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                crate::tr!("Введите цвет в формате #RRGGBB."),
            )
        })?)
    };
    let file = comment_file(path, identity)?;
    if let Some(label) = label {
        rx::fsetxattr(file, LABEL, label.as_bytes(), rx::XattrFlags::empty()).map_err(label_errno)
    } else {
        match rx::fremovexattr(file, LABEL) {
            Ok(()) | Err(rustix::io::Errno::NODATA) => Ok(()),
            Err(error) => Err(label_errno(error)),
        }
    }
}

fn copy_label(source: impl AsFd, destination: impl AsFd) {
    let mut bytes = [0; LABEL_LIMIT];
    if let Ok(size) = rx::fgetxattr(source, LABEL, &mut bytes[..]) {
        let _ = rx::fsetxattr(destination, LABEL, &bytes[..size], rx::XattrFlags::empty());
    }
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
            crate::tr!("Исходная и целевая папки совпадают"),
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
    identity: FileIdentity,
    directory: &Path,
    destination: DirectoryIdentity,
    control: &mut TransferControl<'_, '_>,
) -> io::Result<()> {
    identity.verify(source)?;
    destination.verify(directory)?;
    check_cancel(control.cancelled)?;
    let error = match move_into(source, directory) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    if error.kind() != io::ErrorKind::CrossesDevices && !rename_unsupported(&error) {
        return Err(error);
    }
    identity.verify(source)?;
    let before = if fs::symlink_metadata(source)?.is_dir() {
        Some(tree_snapshot(source, control.cancelled)?)
    } else {
        None
    };
    let copied = copy_staged(
        (source, identity),
        (directory, destination),
        CopyIntent::Ordinary,
        true,
        control,
        &mut |_| CopyChoice::Skip,
    )?;
    if !copied {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let source_kept = |error: io::Error| {
        io::Error::other(crate::trf!(
            "Копия создана. Исходный объект оставлен на месте: {error}",
            error = error
        ))
    };
    // Don't remove the source until the final name has been persisted.
    let synced = (|| -> io::Result<()> {
        destination.verify(directory)?;
        let fd = rx::open(
            directory,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        destination.verify_fd(&fd)?;
        File::from(fd).sync_all()
    })();
    synced.map_err(source_kept)?;
    identity.verify(source).map_err(source_kept)?;
    if let Some(before) = before {
        let after = tree_snapshot(source, control.cancelled).map_err(source_kept)?;
        if before != after {
            return Err(source_kept(source_changed()));
        }
    }
    check_cancel(control.cancelled).map_err(source_kept)?;
    identity.verify(source).map_err(source_kept)?;
    trash(source).map_err(|error| {
        io::Error::other(crate::trf!(
            "Копия создана. Не удалось отправить исходный объект в корзину: {error}",
            error = error
        ))
    })
}

fn tree_snapshot(
    root: &Path,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<std::collections::BTreeMap<PathBuf, FileIdentity>> {
    let mut pending = vec![root.to_owned()];
    let mut entries = std::collections::BTreeMap::new();
    while let Some(path) = pending.pop() {
        check_cancel(cancelled)?;
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            for child in fs::read_dir(&path)? {
                check_cancel(cancelled)?;
                pending.push(child?.path());
                if pending.len() + entries.len() > 100_000 {
                    return Err(io::Error::other(crate::tr!(
                        "Слишком много объектов для проверки перемещения. Используйте F5."
                    )));
                }
            }
        }
        entries.insert(path, FileIdentity::from_metadata(&metadata));
    }
    Ok(entries)
}

pub type CopyProgress<'a> = dyn FnMut(&OsStr, u64, u64) + 'a;

pub(crate) type StageRecorder<'a> = dyn Fn(&Path) -> io::Result<()> + 'a;

pub(crate) fn staging_dir(
    directory: &Path,
    prefix: &str,
    record_stage: Option<&StageRecorder<'_>>,
) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.permissions(fs::Permissions::from_mode(0o700));
    if let Some(record) = record_stage {
        let name = format!("{prefix}{}", gtk::glib::uuid_string_random());
        record(&directory.join(&name))?;
        // The name is already random and recorded, and mkdir never overwrites.
        builder.prefix(&name).rand_bytes(0).tempdir_in(directory)
    } else {
        builder.prefix(prefix).tempdir_in(directory)
    }
}

pub(crate) struct TransferControl<'a, 'f> {
    pub progress: &'a mut Option<&'f mut CopyProgress<'f>>,
    pub cancelled: &'a dyn Fn() -> bool,
    pub verify: bool,
    pub record_stage: Option<&'a StageRecorder<'a>>,
}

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
    pub remember: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum CopyIntent {
    Ordinary,
    // Collecting files from several folders is non-destructive, even if
    // another job already set a queue-wide conflict policy.
    Shelf,
    // None means that the name was absent in the other panel.
    Compared(Option<FileIdentity>),
    // Approval applies only to the exact destination shown in the preview.
    Sync(FileIdentity),
}

pub(crate) fn copy_with_conflicts(
    source: (&Path, FileIdentity),
    target: (&Path, DirectoryIdentity),
    intent: CopyIntent,
    control: &mut TransferControl<'_, '_>,
    resolve: &mut dyn FnMut(CopyConflict) -> CopyChoice,
) -> io::Result<bool> {
    copy_staged(source, target, intent, false, control, resolve)
}

fn copy_staged(
    (source, source_identity): (&Path, FileIdentity),
    (directory, identity): (&Path, DirectoryIdentity),
    intent: CopyIntent,
    moving: bool,
    control: &mut TransferControl<'_, '_>,
    resolve: &mut dyn FnMut(CopyConflict) -> CopyChoice,
) -> io::Result<bool> {
    identity.verify(directory)?;
    let directory = directory.canonicalize()?;
    identity.verify(&directory)?;
    let mut destination = destination_for(source, &directory)?;
    let mut staging = None;
    let mut copy_number = 1;
    let mut keep_both = false;
    loop {
        check_cancel(control.cancelled)?;
        identity.verify(&directory)?;
        let destination_meta = match fs::symlink_metadata(&destination) {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let CopyIntent::Sync(expected) = intent {
            if destination_meta.as_ref().map(FileIdentity::from_metadata) != Some(expected) {
                return Err(io::Error::other(crate::tr!(
                    "Назначение изменилось. Повторите синхронизацию."
                )));
            }
        }
        if let CopyIntent::Compared(expected) = intent {
            if !keep_both && destination_meta.as_ref().map(FileIdentity::from_metadata) != expected
            {
                return Err(io::Error::other(crate::tr!(
                    "Назначение изменилось. Сравните папки заново."
                )));
            }
        }
        let mut replacement = None;
        if let Some(meta) = destination_meta {
            if !keep_both {
                let source_meta = fs::symlink_metadata(source)?;
                let can_replace = !matches!(intent, CopyIntent::Shelf)
                    && source_meta.is_file()
                    && meta.is_file()
                    && (source_meta.dev(), source_meta.ino()) != (meta.dev(), meta.ino());
                let choice = if matches!(intent, CopyIntent::Sync(_)) {
                    CopyChoice::Replace
                } else {
                    resolve(CopyConflict {
                        destination: destination.clone(),
                        can_replace,
                        remember: matches!(intent, CopyIntent::Ordinary),
                    })
                };
                match choice {
                    CopyChoice::Skip => return Ok(false),
                    CopyChoice::KeepBoth => keep_both = true,
                    CopyChoice::Replace if can_replace => {
                        replacement = Some(FileIdentity::from_metadata(&meta))
                    }
                    CopyChoice::Replace => {
                        return Err(io::Error::other(crate::tr!(
                            "Заменять можно только разные обычные файлы."
                        )));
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
                staging.insert(stage_copy(source, &directory, moving, control)?)
            }
        }
        .path()
        .join("item");
        check_cancel(control.cancelled)?;
        identity.verify(&directory)?;
        source_identity.verify(source)?;
        if let Some(replacement) = replacement {
            if !fs::symlink_metadata(&staged)?.is_file() {
                return Err(io::Error::other(crate::tr!("Исходный файл изменился.")));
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

pub(crate) fn copy_name(source: &Path, directory: &Path, number: usize) -> io::Result<PathBuf> {
    let stem = source.file_stem().ok_or(io::ErrorKind::InvalidInput)?;
    let suffix = crate::trf!(" (копия {number})", number = number);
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
    moving: bool,
    control: &mut TransferControl<'_, '_>,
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
                    crate::tr!("Нельзя скопировать папку внутрь неё самой"),
                ));
            }
        }
    }

    // Keep incomplete trees hidden, and only expose a completed copy via atomic rename.
    let staging = staging_dir(directory, ".ar4y-copy-", control.record_stage)?;
    let staged = staging.path().join("item");
    let stat = rx::stat(staging.path())?;
    let mut tree = CopyTree {
        ancestors: vec![(stat.st_dev, stat.st_ino)],
        hard_links: HashMap::new(),
        moving,
    };
    copy_entry(&source_parent, name, &staged, &mut tree, control)?;
    if moving {
        File::open(staging.path())?.sync_all()?;
    }
    Ok(staging)
}

fn check_cancel(cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            crate::tr!("Операция отменена."),
        ))
    } else {
        Ok(())
    }
}

pub(crate) fn publish_copy(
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

struct CopyTree {
    ancestors: Vec<(u64, u64)>,
    hard_links: HashMap<(u64, u64), (PathBuf, rx::Stat)>,
    moving: bool,
}

fn same_source(left: &rx::Stat, right: &rx::Stat) -> bool {
    left.st_dev == right.st_dev
        && left.st_ino == right.st_ino
        && left.st_mode == right.st_mode
        && left.st_size == right.st_size
        && (left.st_mtime, left.st_mtime_nsec) == (right.st_mtime, right.st_mtime_nsec)
        && (left.st_ctime, left.st_ctime_nsec) == (right.st_ctime, right.st_ctime_nsec)
}

fn source_changed() -> io::Error {
    io::Error::other(crate::tr!(
        "Исходный объект изменился во время копирования."
    ))
}

pub(crate) fn verify_copied_file(
    mut input: &File,
    before: &fs::Metadata,
    copied: u64,
) -> io::Result<()> {
    // Reaching st_size doesn't imply EOF (e.g. procfs can report zero for a
    // readable file). Never publish the prefix as though it were the whole file.
    match input.read_exact(&mut [0]) {
        Ok(()) => {
            return Err(io::Error::other(crate::tr!(
                "Размер исходного файла не соответствует его содержимому."
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {}
        Err(error) => return Err(error),
    }
    let after = input.metadata()?;
    if copied != before.len()
        || after.len() != before.len()
        || FileIdentity::from_metadata(before) != FileIdentity::from_metadata(&after)
        || (before.mtime(), before.mtime_nsec()) != (after.mtime(), after.mtime_nsec())
    {
        return Err(source_changed());
    }
    Ok(())
}

fn verify_bytes(
    input: &File,
    output: &File,
    size: u64,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut left = vec![0; size.min(256 * 1024) as usize];
    let mut right = vec![0; left.len()];
    let mut offset = 0;
    while offset < size {
        check_cancel(cancelled)?;
        let n = (size - offset).min(left.len() as u64) as usize;
        input.read_exact_at(&mut left[..n], offset)?;
        output.read_exact_at(&mut right[..n], offset)?;
        if left[..n] != right[..n] {
            return Err(io::Error::other(crate::tr!(
                "Содержимое копии отличается от оригинала."
            )));
        }
        offset += n as u64;
    }
    if output.metadata()?.len() != size {
        return Err(io::Error::other(crate::tr!(
            "Размер копии отличается от оригинала."
        )));
    }
    Ok(())
}

fn copy_entry(
    parent: impl AsFd,
    name: &OsStr,
    destination: &Path,
    tree: &mut CopyTree,
    control: &mut TransferControl<'_, '_>,
) -> io::Result<()> {
    let parent = parent.as_fd();
    check_cancel(control.cancelled)?;
    let stat = rx::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let id = (stat.st_dev, stat.st_ino);
    let ty = rx::FileType::from_raw_mode(stat.st_mode);
    let remember_link = tree.moving
        && stat.st_nlink > 1
        && matches!(ty, rx::FileType::RegularFile | rx::FileType::Symlink);
    if remember_link {
        if let Some((first, before)) = tree.hard_links.get(&id) {
            if !same_source(before, &stat) {
                return Err(source_changed());
            }
            // Deliberately don't dereference a hard-linked symbolic link.
            rx::linkat(rx::CWD, first, rx::CWD, destination, AtFlags::empty())?;
            if !same_source(&stat, &rx::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?) {
                return Err(source_changed());
            }
            return Ok(());
        }
    }
    match ty {
        rx::FileType::Directory => {
            let input = File::from(rx::openat(
                parent,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            if !same_source(&stat, &rx::fstat(&input)?) {
                return Err(source_changed());
            }
            let metadata = tree.moving.then(|| input.metadata()).transpose()?;
            if tree.ancestors.len() > 256 || tree.ancestors.contains(&id) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    crate::tr!("Цикл или слишком глубокое дерево каталогов"),
                ));
            }
            // Populate with private permissions, then restore metadata for F6.
            fs::DirBuilder::new().mode(0o700).create(destination)?;
            tree.ancestors.push(id);
            for item in Dir::read_from(&input)? {
                check_cancel(control.cancelled)?;
                let item = item?;
                let name: &CStr = item.file_name();
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                let name = OsStr::from_bytes(name.to_bytes());
                copy_entry(&input, name, &destination.join(name), tree, control)?;
            }
            tree.ancestors.pop();
            let output = File::from(rx::open(
                destination,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            if let Some(metadata) = metadata {
                preserve_move_metadata(&input, &output, &metadata)?;
                output.sync_all()?;
            } else {
                copy_comment(&input, &output);
                copy_label(&input, &output);
            }
        }
        rx::FileType::Symlink => {
            let target = rx::readlinkat(parent, name, Vec::new())?;
            symlink(OsStr::from_bytes(target.as_bytes()), destination)?;
            if tree.moving {
                let output = fs::symlink_metadata(destination)?;
                if output.uid() != stat.st_uid || output.gid() != stat.st_gid {
                    rx::chownat(
                        rx::CWD,
                        destination,
                        Some(rx::Uid::from_raw(stat.st_uid)),
                        Some(rx::Gid::from_raw(stat.st_gid)),
                        AtFlags::SYMLINK_NOFOLLOW,
                    )?;
                }
                rx::utimensat(
                    rx::CWD,
                    destination,
                    &rx::Timestamps {
                        last_access: rx::Timespec {
                            tv_sec: stat.st_atime,
                            tv_nsec: stat.st_atime_nsec as i64,
                        },
                        last_modification: rx::Timespec {
                            tv_sec: stat.st_mtime,
                            tv_nsec: stat.st_mtime_nsec as i64,
                        },
                    },
                    AtFlags::SYMLINK_NOFOLLOW,
                )?;
            }
        }
        rx::FileType::RegularFile => {
            let fd = rx::openat(
                parent,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            if !same_source(&stat, &rx::fstat(&fd)?) {
                return Err(source_changed());
            }
            let mut input = File::from(fd);
            let metadata = input.metadata()?;
            // F5 honors the umask. In the private F6 staging tree we restore the mode later.
            let mut output = OpenOptions::new()
                .read(control.verify)
                .write(true)
                .create_new(true)
                .mode(if tree.moving {
                    0o600
                } else {
                    metadata.mode() & 0o777
                })
                .open(destination)?;
            let total = metadata.len();
            let mut copied = 0;
            if let Some(update) = control.progress.as_mut() {
                update(name, copied, total);
            }
            while copied < total {
                check_cancel(control.cancelled)?;
                let chunk = io::copy(
                    &mut (&mut input).take((total - copied).min(4 * 1024 * 1024)),
                    &mut output,
                )?;
                if chunk == 0 {
                    return Err(source_changed());
                }
                copied += chunk;
                if let Some(update) = control.progress.as_mut() {
                    update(name, copied, total);
                }
            }
            check_cancel(control.cancelled)?;
            verify_copied_file(&input, &metadata, copied)?;
            if control.verify {
                output.sync_all()?;
                verify_bytes(&input, &output, copied, control.cancelled)?;
                verify_copied_file(&input, &metadata, copied)?;
            }
            if tree.moving {
                preserve_move_metadata(&input, &output, &metadata)?;
            } else {
                copy_comment(&input, &output);
                copy_label(&input, &output);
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
            }
            // Surface delayed write/space errors before replacing anything.
            output.sync_all()?;
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                crate::tr!("Специальные файлы не копируются"),
            ));
        }
    }
    if !same_source(&stat, &rx::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?) {
        return Err(source_changed());
    }
    if remember_link {
        tree.hard_links.insert(id, (destination.to_owned(), stat));
    }
    Ok(())
}

fn xattr_names(file: &File) -> io::Result<Vec<u8>> {
    match rx::flistxattr_query(file) {
        Ok(0) | Err(rustix::io::Errno::OPNOTSUPP) => Ok(Vec::new()),
        Ok(size) => {
            let mut names = vec![0; size];
            let used = rx::flistxattr(file, &mut names[..])?;
            names.truncate(used);
            Ok(names)
        }
        Err(error) => Err(error.into()),
    }
}

fn posix_acl(name: &[u8]) -> bool {
    matches!(
        name,
        b"system.posix_acl_access" | b"system.posix_acl_default"
    )
}

fn preserve_move_metadata(source: &File, target: &File, metadata: &fs::Metadata) -> io::Result<()> {
    let names = xattr_names(source)?;
    let mode = metadata.mode() & 0o7777;
    // Do not recreate privileged file capabilities or set-id executables in a
    // different security context. Refuse F6 rather than silently dropping them.
    if (!metadata.is_dir() && mode & 0o6000 != 0)
        || names
            .split(|&byte| byte == 0)
            .any(|name| name == b"security.capability")
    {
        return Err(io::Error::other(crate::tr!(
            "Нельзя безопасно перенести файл с привилегиями между томами. Исходник не изменён."
        )));
    }
    let existing = target.metadata()?;
    if existing.uid() != metadata.uid() || existing.gid() != metadata.gid() {
        rx::fchown(
            target,
            Some(rx::Uid::from_raw(metadata.uid())),
            Some(rx::Gid::from_raw(metadata.gid())),
        )?;
    }
    if target.metadata()?.mode() & 0o7777 != mode {
        rx::fchmod(target, Mode::from_bits_truncate(mode))?;
    }
    // Remove any default or access ACL inherited from the destination's parent.
    let destination_names = xattr_names(target)?;
    for name in destination_names
        .split(|&byte| byte == 0)
        .filter(|name| posix_acl(name))
    {
        if !names.split(|&byte| byte == 0).any(|source| source == name) {
            rx::fremovexattr(target, OsStr::from_bytes(name))?;
        }
    }
    for name in names
        .split(|&byte| byte == 0)
        .filter(|name| name.starts_with(b"user.") || posix_acl(name))
    {
        let name = OsStr::from_bytes(name);
        let len = rx::fgetxattr_query(source, name)?;
        let mut value = vec![0; len];
        let used = rx::fgetxattr(source, name, &mut value[..])?;
        if used != len {
            return Err(source_changed());
        }
        rx::fsetxattr(target, name, &value, rx::XattrFlags::empty())?;
    }
    let actual = target.metadata()?;
    if actual.mode() & 0o7777 != mode
        || actual.uid() != metadata.uid()
        || actual.gid() != metadata.gid()
    {
        return Err(io::Error::other(crate::tr!(
            "Том назначения не сохранил права или владельца. Исходник не изменён."
        )));
    }
    target.set_times(
        FileTimes::new()
            .set_accessed(metadata.accessed()?)
            .set_modified(metadata.modified()?),
    )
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
