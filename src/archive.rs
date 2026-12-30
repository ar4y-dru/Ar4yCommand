mod native;

use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock},
};

use rustix::fs::{self as rx, Mode, OFlags};

use crate::{
    file_commands::{Selected, regular},
    files::{self, DirectoryIdentity, FileIdentity},
    locations::{Entry, Kind as EntryKind, Listing, Location},
    plugins::{self, PluginType},
    wcx,
};
use native::{Format, Header, Kind as NativeKind, Library, Reader, Writer};

const MAX_ENTRIES: usize = 50_000;
const MAX_NAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_EXPANDED: u64 = 1 << 40;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn has_libarchive_suffix(path: &Path) -> bool {
    let name = path.as_os_str().as_bytes();
    [
        ".zip", ".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tar.xz", ".txz", ".tar.zst",
        ".tzst", ".7z", ".rar",
    ]
    .into_iter()
    .any(|suffix| {
        name.len() >= suffix.len()
            && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
    })
}

fn wcx_plugin_for(path: &Path) -> Option<PathBuf> {
    plugins::enabled_plugin_paths(PluginType::Wcx)
        .into_iter()
        .find(|plugin| matches!(wcx::can_handle(plugin, path), Ok(Some(true))))
}

pub fn supported(path: &Path) -> bool {
    has_libarchive_suffix(path) || wcx_plugin_for(path).is_some()
}

fn safe_path(path: &Path) -> io::Result<PathBuf> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty()
        || bytes.len() > 4095
        || bytes.contains(&b'\\')
        || bytes.get(1) == Some(&b':')
    {
        return Err(invalid(crate::tr!("Недопустимое имя внутри архива.")));
    }
    let mut result = PathBuf::new();
    for (depth, component) in path.components().enumerate() {
        match component {
            Component::CurDir => {}
            Component::Normal(name)
                if depth < MAX_DEPTH
                    && name.len() <= 255
                    && name.as_bytes().get(1) != Some(&b':') =>
            {
                result.push(name);
            }
            _ => return Err(invalid(crate::tr!("Недопустимый путь внутри архива."))),
        }
    }
    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Regular,
    Directory,
    Unsupported,
}

impl From<NativeKind> for Kind {
    fn from(kind: NativeKind) -> Self {
        match kind {
            NativeKind::Regular => Self::Regular,
            NativeKind::Directory => Self::Directory,
            NativeKind::Unsupported => Self::Unsupported,
        }
    }
}

impl From<wcx::EntryKind> for Kind {
    fn from(kind: wcx::EntryKind) -> Self {
        match kind {
            wcx::EntryKind::Regular => Self::Regular,
            wcx::EntryKind::Directory => Self::Directory,
            wcx::EntryKind::Unsupported => Self::Unsupported,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Item {
    kind: Kind,
    size: Option<u64>,
    explicit: bool,
}

#[derive(Debug)]
enum Backend {
    Libarchive,
    Wcx(PathBuf),
}

#[derive(Debug)]
pub struct Index {
    path: PathBuf,
    identity: FileIdentity,
    backend: Backend,
    entries: BTreeMap<PathBuf, Item>,
    gzip_checked: OnceLock<()>,
}

impl PartialEq for Index {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.identity == other.identity
    }
}

impl Eq for Index {}

fn same_file(file: &File, expected: FileIdentity) -> io::Result<()> {
    if FileIdentity::from_metadata(&file.metadata()?) == expected {
        Ok(())
    } else {
        Err(invalid(crate::tr!(
            "Архив или исходный файл изменился. Откройте его заново."
        )))
    }
}

fn open_reader<'a>(
    api: &'a Library,
    path: &Path,
    identity: FileIdentity,
) -> io::Result<Reader<'a>> {
    let file = regular(path)?;
    same_file(&file, identity)?;
    Reader::open(api, file)
}

fn backend_error(error: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn insert_entry(
    entries: &mut BTreeMap<PathBuf, Item>,
    bytes: &mut usize,
    name: PathBuf,
    kind: Kind,
    size: Option<u64>,
) -> io::Result<()> {
    if let Some(old) = entries.get(&name) {
        if old.explicit || kind != Kind::Directory {
            return Err(invalid(crate::tr!(
                "В архиве повторяется путь или конфликтуют типы объектов."
            )));
        }
    } else {
        *bytes += name.as_os_str().len();
    }
    entries.insert(
        name.clone(),
        Item {
            kind,
            size,
            explicit: true,
        },
    );
    for parent in name
        .ancestors()
        .skip(1)
        .take_while(|path| !path.as_os_str().is_empty())
    {
        match entries.get(parent) {
            Some(old) if old.kind != Kind::Directory => {
                return Err(invalid(crate::tr!("В архиве конфликтуют типы объектов.")));
            }
            Some(_) => {}
            None => {
                entries.insert(
                    parent.to_owned(),
                    Item {
                        kind: Kind::Directory,
                        size: None,
                        explicit: false,
                    },
                );
                *bytes += parent.as_os_str().len();
            }
        }
    }
    if entries.len() > MAX_ENTRIES || *bytes > MAX_NAME_BYTES {
        return Err(invalid(crate::tr!("Список объектов архива слишком велик.")));
    }
    Ok(())
}

impl Index {
    pub fn open(path: PathBuf, identity: FileIdentity) -> io::Result<Arc<Self>> {
        identity.verify(&path)?;
        let backend = wcx_plugin_for(&path)
            .map(Backend::Wcx)
            .unwrap_or(Backend::Libarchive);
        let mut entries = BTreeMap::<PathBuf, Item>::new();
        let mut bytes = 0;
        let mut count = 0;
        match &backend {
            Backend::Wcx(plugin) => {
                let listed = wcx::list(plugin, &path, &|| false).map_err(backend_error)?;
                for entry in listed {
                    count += 1;
                    if count > MAX_ENTRIES {
                        return Err(invalid(crate::tr!("В архиве слишком много объектов.")));
                    }
                    let name = safe_path(&entry.name)?;
                    if name.as_os_str().is_empty() {
                        return Err(invalid(crate::tr!("Недопустимая запись корня архива.")));
                    }
                    insert_entry(
                        &mut entries,
                        &mut bytes,
                        name,
                        Kind::from(entry.kind),
                        entry.size,
                    )?;
                }
            }
            Backend::Libarchive => {
                let api = Library::open()?;
                let mut reader = open_reader(&api, &path, identity)?;
                while let Some(Header { name, kind, size }) = reader.next_header()? {
                    count += 1;
                    if count > MAX_ENTRIES {
                        return Err(invalid(crate::tr!("В архиве слишком много объектов.")));
                    }
                    let name = safe_path(&name)?;
                    let kind = Kind::from(kind);
                    if name.as_os_str().is_empty() {
                        if kind != Kind::Directory {
                            return Err(invalid(crate::tr!("Недопустимая запись корня архива.")));
                        }
                        continue;
                    }
                    insert_entry(&mut entries, &mut bytes, name, kind, size)?;
                }
                same_file(&reader.file, identity)?;
            }
        }
        identity.verify(&path)?;
        Ok(Arc::new(Self {
            path,
            identity,
            backend,
            entries,
            gzip_checked: OnceLock::new(),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn listing(self: &Arc<Self>, folder: PathBuf, hidden: bool) -> io::Result<Listing> {
        self.identity.verify(&self.path)?;
        if !folder.as_os_str().is_empty()
            && !self
                .entries
                .get(&folder)
                .is_some_and(|v| v.kind == Kind::Directory)
        {
            return Err(invalid(crate::tr!("Папка не найдена в архиве.")));
        }
        let mut entries = Vec::new();
        for (path, member) in &self.entries {
            if path.parent() != Some(folder.as_path()) {
                continue;
            }
            let name = path.file_name().expect("validated member name");
            if !hidden && name.as_bytes().starts_with(b".") {
                continue;
            }
            entries.push(Entry {
                name: files::display(name),
                location: Location::Archive(Arc::clone(self), path.clone()),
                kind: match member.kind {
                    Kind::Directory => EntryKind::Directory,
                    Kind::Regular => EntryKind::File,
                    Kind::Unsupported => EntryKind::Other,
                },
                size: (member.kind == Kind::Regular)
                    .then_some(member.size)
                    .flatten(),
                modified: None,
                identity: None,
                remote_identity: None,
                label: None,
            });
        }
        entries.sort_by_cached_key(|entry| {
            (
                entry.kind != EntryKind::Directory,
                entry.name.to_lowercase(),
            )
        });
        Ok(Listing {
            location: Location::Archive(Arc::clone(self), folder),
            entries,
            vanished: 0,
        })
    }

    pub fn preview(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>> {
        if !self
            .entries
            .get(path)
            .is_some_and(|member| member.kind == Kind::Regular)
        {
            return Err(invalid(crate::tr!(
                "Для просмотра выберите обычный файл в архиве."
            )));
        }
        if let Backend::Wcx(plugin) = &self.backend {
            self.identity.verify(&self.path)?;
            let temporary = tempfile::Builder::new()
                .prefix(".ar4y-wcx-preview-")
                .tempdir()?;
            let output = temporary.path().join("member");
            wcx::extract(plugin, &self.path, path, &output, &|| false).map_err(backend_error)?;
            self.identity.verify(&self.path)?;
            let mut file = File::open(&output)?;
            let mut buffer = Vec::new();
            (&mut file).take(limit + 1).read_to_end(&mut buffer)?;
            return Ok(buffer);
        }
        let api = Library::open()?;
        let mut reader = open_reader(&api, &self.path, self.identity)?;
        while let Some(header) = reader.next_header()? {
            if safe_path(&header.name)? == path && Kind::from(header.kind) == Kind::Regular {
                let mut buffer = Vec::new();
                (&mut reader).take(limit + 1).read_to_end(&mut buffer)?;
                same_file(&reader.file, self.identity)?;
                self.identity.verify(&self.path)?;
                return Ok(buffer);
            }
        }
        Err(invalid(crate::tr!("Файл не найден в архиве.")))
    }

    /// Stage one member (or the whole archive when `member` is empty) next to
    /// the target. Links, special files and collisions can never reach the target.
    pub fn stage(
        &self,
        member: &Path,
        directory: &Path,
        cancel: &dyn Fn() -> bool,
        progress: &mut files::CopyProgress<'_>,
        record_stage: Option<&files::StageRecorder<'_>>,
    ) -> io::Result<tempfile::TempDir> {
        self.stage_limited(
            member,
            directory,
            cancel,
            progress,
            record_stage,
            MAX_EXPANDED,
        )
    }

    fn stage_limited(
        &self,
        member: &Path,
        directory: &Path,
        cancel: &dyn Fn() -> bool,
        progress: &mut files::CopyProgress<'_>,
        record_stage: Option<&files::StageRecorder<'_>>,
        max_expanded: u64,
    ) -> io::Result<tempfile::TempDir> {
        if let Backend::Wcx(plugin) = &self.backend {
            if max_expanded != MAX_EXPANDED {
                return Err(invalid(crate::tr!(
                    "Архив превышает допустимый размер распаковки."
                )));
            }
            return self.stage_wcx(plugin, member, directory, cancel, record_stage);
        }
        let all = member.as_os_str().is_empty();
        let folder = all
            || match self.entries.get(member).map(|entry| entry.kind) {
                Some(Kind::Directory) => true,
                Some(Kind::Regular) => false,
                _ => {
                    return Err(invalid(crate::tr!(
                        "Ссылки и специальные файлы из архивов не извлекаются."
                    )));
                }
            };
        if self.gzip_checked.get().is_none() {
            verify_gzip(&self.path, self.identity, cancel, max_expanded)?;
            let _ = self.gzip_checked.set(());
        }
        let private = files::staging_dir(directory, ".ar4y-extract-", record_stage)?;
        let item = private.path().join("item");
        if folder {
            make_private_dir(&item)?;
        }
        for (name, entry) in &self.entries {
            let Ok(relative) = name.strip_prefix(member) else {
                continue;
            };
            match entry.kind {
                Kind::Unsupported => {
                    return Err(invalid(crate::tr!(
                        "Ссылки и специальные файлы из архивов не извлекаются."
                    )));
                }
                Kind::Directory if !relative.as_os_str().is_empty() => {
                    make_private_dir(&item.join(relative))?
                }
                _ => {}
            }
        }
        let api = Library::open()?;
        let mut reader = open_reader(&api, &self.path, self.identity)?;
        let mut extracted = 0;
        let mut remaining = self
            .entries
            .iter()
            .filter(|(name, item)| name.starts_with(member) && item.kind == Kind::Regular)
            .count();
        while remaining != 0 {
            interrupt(cancel)?;
            let Some(header) = reader.next_header()? else {
                return Err(invalid(crate::tr!(
                    "В архиве не найдены все выбранные файлы."
                )));
            };
            let name = safe_path(&header.name)?;
            let Ok(relative) = name.strip_prefix(member) else {
                continue;
            };
            if Kind::from(header.kind) != Kind::Regular {
                continue;
            }
            let path = if relative.as_os_str().is_empty() {
                item.clone()
            } else {
                item.join(relative)
            };
            let mut output = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(path)?;
            let name = name
                .file_name()
                .ok_or_else(|| invalid(crate::tr!("У файла нет имени.")))?;
            progress(name, 0, header.size.unwrap_or(0));
            let size = transfer(
                &mut reader,
                &mut output,
                header.size,
                max_expanded - extracted,
                cancel,
                |written| {
                    progress(name, written, header.size.unwrap_or(0));
                },
            )?;
            output.sync_all()?;
            extracted += size;
            remaining -= 1;
        }
        same_file(&reader.file, self.identity)?;
        self.identity.verify(&self.path)?;
        interrupt(cancel)?;
        Ok(private)
    }

    fn stage_wcx(
        &self,
        plugin: &Path,
        member: &Path,
        directory: &Path,
        cancel: &dyn Fn() -> bool,
        record_stage: Option<&files::StageRecorder<'_>>,
    ) -> io::Result<tempfile::TempDir> {
        let all = member.as_os_str().is_empty();
        let folder = all
            || match self.entries.get(member).map(|entry| entry.kind) {
                Some(Kind::Directory) => true,
                Some(Kind::Regular) => false,
                _ => {
                    return Err(invalid(crate::tr!(
                        "Ссылки и специальные файлы из архивов не извлекаются."
                    )));
                }
            };
        self.identity.verify(&self.path)?;
        let private = files::staging_dir(directory, ".ar4y-extract-", record_stage)?;
        let item = private.path().join("item");
        if folder {
            make_private_dir(&item)?;
        }
        interrupt(cancel)?;
        wcx::extract(plugin, &self.path, member, &item, cancel).map_err(backend_error)?;
        interrupt(cancel)?;
        validate_extracted_tree(&item, cancel)?;
        self.identity.verify(&self.path)?;
        Ok(private)
    }
}

fn validate_extracted_tree(root: &Path, cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    let metadata = fs::symlink_metadata(root).map_err(|error| {
        invalid(&crate::trf!(
            "WCX-плагин не создал извлечённый объект: {error}",
            error = error
        ))
    })?;
    if metadata.file_type().is_symlink() || !(metadata.is_file() || metadata.is_dir()) {
        return Err(invalid(crate::tr!(
            "WCX-плагин создал недопустимый объект."
        )));
    }

    let mut count = 0_usize;
    let mut name_bytes = 0_usize;
    let mut expanded = 0_u64;
    let mut directories = Vec::new();
    if metadata.is_file() {
        count = 1;
        expanded = metadata.len();
        if expanded > MAX_EXPANDED {
            return Err(invalid(crate::tr!(
                "Архив превышает допустимый размер распаковки."
            )));
        }
    } else {
        directories.push(root.to_owned());
    }

    while let Some(directory) = directories.pop() {
        interrupt(cancelled)?;
        for entry in fs::read_dir(&directory)? {
            interrupt(cancelled)?;
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map_err(|_| invalid(crate::tr!("Недопустимый путь внутри архива.")))?;
            let safe = safe_path(relative)?;
            if safe != relative {
                return Err(invalid(crate::tr!("Недопустимый путь внутри архива.")));
            }
            count += 1;
            name_bytes = name_bytes.saturating_add(relative.as_os_str().len());
            if count > MAX_ENTRIES || name_bytes > MAX_NAME_BYTES {
                return Err(invalid(crate::tr!("Список объектов архива слишком велик.")));
            }
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                return Err(invalid(crate::tr!(
                    "Ссылки и специальные файлы из архивов не извлекаются."
                )));
            }
            if metadata.is_dir() {
                directories.push(path);
            } else if metadata.is_file() {
                expanded = expanded
                    .checked_add(metadata.len())
                    .filter(|total| *total <= MAX_EXPANDED)
                    .ok_or_else(|| {
                        invalid(crate::tr!("Архив превышает допустимый размер распаковки."))
                    })?;
            } else {
                return Err(invalid(crate::tr!(
                    "WCX-плагин создал недопустимый объект."
                )));
            }
        }
    }
    Ok(())
}

fn make_private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

fn interrupt(cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}

fn transfer(
    input: &mut impl Read,
    output: &mut impl Write,
    expected: Option<u64>,
    max: u64,
    cancelled: &dyn Fn() -> bool,
    mut update: impl FnMut(u64),
) -> io::Result<u64> {
    let max = expected.unwrap_or(max).min(max);
    let mut total = 0;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        interrupt(cancelled)?;
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > max {
            return Err(invalid(crate::tr!(
                "Данные превышают заявленный размер или лимит распаковки."
            )));
        }
        output.write_all(&buffer[..n])?;
        update(total);
    }
    if expected.is_some_and(|size| size != total) {
        return Err(invalid(crate::tr!(
            "Данные неполные: размер не совпал с заголовком."
        )));
    }
    Ok(total)
}

/// Match each regular member separately, with one shared decompression budget.
pub(crate) fn matches_content(
    path: &Path,
    mut remaining: u64,
    cancelled: &dyn Fn() -> bool,
    matches: impl Fn(&[u8]) -> bool,
) -> io::Result<bool> {
    let api = Library::open()?;
    let mut reader = Reader::open(&api, regular(path)?)?;
    let mut data = Vec::new();
    let mut count = 0;
    let mut found = false;
    loop {
        interrupt(cancelled)?;
        let Some(header) = reader.next_header()? else {
            break;
        };
        count += 1;
        if count > MAX_ENTRIES {
            return Err(invalid(crate::tr!("В архиве слишком много объектов.")));
        }
        if Kind::from(header.kind) != Kind::Regular {
            continue;
        }
        data.clear();
        remaining -= transfer(
            &mut reader,
            &mut data,
            header.size,
            remaining,
            cancelled,
            |_| (),
        )?;
        found = found || matches(&data);
    }
    Ok(found)
}

fn verify_gzip(
    path: &Path,
    identity: FileIdentity,
    cancel: &dyn Fn() -> bool,
    max_expanded: u64,
) -> io::Result<()> {
    let file = regular(path)?;
    same_file(&file, identity)?;
    let mut input = BufReader::new(file);
    if input.fill_buf()?.starts_with(&[0x1f, 0x8b]) {
        // The libarchive gzip filter does not validate the trailer's CRC/ISIZE.
        // Read through every member's trailer, not just the TAR end marker.
        transfer(
            &mut flate2::bufread::MultiGzDecoder::new(&mut input),
            &mut io::sink(),
            None,
            max_expanded,
            cancel,
            |_| (),
        )
        .map_err(|error| {
            if error.kind() == io::ErrorKind::Interrupted {
                error
            } else {
                invalid(&crate::trf!(
                    "Проверка целостности GZIP не пройдена: {error}",
                    error = error
                ))
            }
        })?;
    }
    same_file(input.get_ref(), identity)?;
    identity.verify(path)
}

pub fn verify(path: &Path, identity: FileIdentity) -> io::Result<()> {
    if let Some(plugin) = wcx_plugin_for(path) {
        identity.verify(path)?;
        wcx::verify(&plugin, path, &|| false).map_err(backend_error)?;
        identity.verify(path)?;
        return Ok(());
    }
    verify_gzip(path, identity, &|| false, MAX_EXPANDED)?;
    let api = Library::open()?;
    let mut reader = open_reader(&api, path, identity)?;
    let mut total = 0;
    let mut count = 0;
    while let Some(header) = reader.next_header()? {
        safe_path(&header.name)?;
        count += 1;
        if count > MAX_ENTRIES {
            return Err(invalid(crate::tr!("В архиве слишком много объектов.")));
        }
        if Kind::from(header.kind) == Kind::Regular {
            total += transfer(
                &mut reader,
                &mut io::sink(),
                header.size,
                MAX_EXPANDED - total,
                &|| false,
                |_| (),
            )?;
        }
    }
    same_file(&reader.file, identity)?;
    identity.verify(path)
}

pub fn extract(path: &Path, identity: FileIdentity, target: &Path) -> io::Result<()> {
    extract_limited(path, identity, target, MAX_EXPANDED)
}

pub(crate) fn extract_limited(
    path: &Path,
    identity: FileIdentity,
    target: &Path,
    max_expanded: u64,
) -> io::Result<()> {
    let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let directory = DirectoryIdentity::from_path(parent)?;
    if max_expanded != MAX_EXPANDED {
        verify_gzip(path, identity, &|| false, max_expanded)?;
    }
    let index = Index::open(path.to_owned(), identity)?;
    if max_expanded != MAX_EXPANDED {
        let _ = index.gzip_checked.set(());
    }
    let stage = index.stage_limited(
        Path::new(""),
        parent,
        &|| false,
        &mut |_, _, _| (),
        None,
        max_expanded,
    )?;
    directory.verify(parent)?;
    files::publish(&stage.path().join("item"), target)
}

pub fn pack_zip(selected: &[Selected], target: &Path) -> io::Result<()> {
    pack_native(selected, target, Format::Zip)
}

pub fn pack_tar_gz(selected: &[Selected], target: &Path) -> io::Result<()> {
    pack_native(selected, target, Format::TarGz)
}

fn pack_native(selected: &[Selected], target: &Path, format: Format) -> io::Result<()> {
    let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let canonical = parent.canonicalize()?;
    let directory = DirectoryIdentity::from_path(parent)?;
    for (path, identity) in selected {
        identity.verify(path)?;
        if fs::symlink_metadata(path)?.is_dir() && canonical.starts_with(path.canonicalize()?) {
            return Err(invalid(crate::tr!(
                "Нельзя создать архив внутри выбранной папки."
            )));
        }
    }
    let mut names = HashSet::new();
    let api = Library::open()?;
    let prefix = match format {
        Format::Zip => ".ar4y-zip-",
        Format::TarGz => ".ar4y-tar-gz-",
    };
    let stage = tempfile::Builder::new()
        .prefix(prefix)
        .tempfile_in(parent)?;
    let metadata = stage.as_file().metadata()?;
    let mut writer = Writer::open(&api, stage.as_file(), format)?;
    let mut count = 0;
    let mut expanded = 0;
    for (path, expected) in selected {
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        if !names.insert(name) {
            return Err(invalid(crate::tr!("У выбранных объектов совпадают имена.")));
        }
        let fd = rx::open(
            path.parent().ok_or(io::ErrorKind::InvalidInput)?,
            OFlags::PATH | OFlags::DIRECTORY,
            Mode::empty(),
        )?;
        add_entry(
            &mut writer,
            &fd,
            Path::new(name),
            Path::new(name),
            Some(*expected),
            &mut vec![(metadata.dev(), metadata.ino())],
            &mut count,
            &mut expanded,
        )?;
    }
    writer.close()?;
    directory.verify(parent)?;
    FileIdentity::from_metadata(&stage.as_file().metadata()?).verify(stage.path())?;
    files::publish_copy(stage.path(), target, files::publish)
}

#[allow(clippy::too_many_arguments)]
fn add_entry(
    writer: &mut Writer<'_>,
    parent: &impl std::os::fd::AsFd,
    name: &Path,
    path: &Path,
    expected: Option<FileIdentity>,
    ancestors: &mut Vec<(u64, u64)>,
    count: &mut usize,
    expanded: &mut u64,
) -> io::Result<()> {
    safe_path(path)?;
    *count += 1;
    if *count > MAX_ENTRIES {
        return Err(invalid(crate::tr!("В архиве слишком много объектов.")));
    }
    let stat = rx::statat(parent, name, rx::AtFlags::SYMLINK_NOFOLLOW)?;
    if !matches!(
        rx::FileType::from_raw_mode(stat.st_mode),
        rx::FileType::RegularFile | rx::FileType::Directory
    ) {
        return Err(invalid(crate::tr!(
            "В архив можно упаковать только обычные файлы и папки."
        )));
    }
    let fd = rx::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut input = File::from(fd);
    let metadata = input.metadata()?;
    let identity = FileIdentity::from_metadata(&metadata);
    let id = (metadata.dev(), metadata.ino());
    if ancestors.contains(&id) {
        return Err(invalid(crate::tr!(
            "Нельзя упаковать циклическое дерево каталогов или сам архив."
        )));
    }
    if expected.is_some_and(|expected| expected != identity) {
        return Err(invalid(crate::tr!("Исходный объект изменился.")));
    }
    if metadata.is_dir() {
        writer.entry(path, None)?;
        writer.end_entry()?;
        ancestors.push(id);
        for entry in rx::Dir::read_from(&input)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            let name = Path::new(OsStr::from_bytes(name));
            add_entry(
                writer,
                &input,
                name,
                &path.join(name),
                None,
                ancestors,
                count,
                expanded,
            )?;
        }
        ancestors.pop();
    } else if metadata.is_file() {
        writer.entry(path, Some(metadata.len()))?;
        let written = transfer(
            &mut input,
            writer,
            Some(metadata.len()),
            MAX_EXPANDED.saturating_sub(*expanded),
            &|| false,
            |_| (),
        )?;
        *expanded += written;
        writer.end_entry()?;
    } else {
        return Err(invalid(crate::tr!("Тип исходного объекта изменился.")));
    }
    same_file(&input, identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn zip_lists_folders_previews_and_extracts_without_replacing() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("tree");
        fs::create_dir_all(source.join("empty"))?;
        fs::write(source.join("hello.txt"), b"fixture")?;
        let bundle = root.path().join("bundle.zip");
        let selection = [(source.clone(), FileIdentity::from_path(&source)?)];
        pack_zip(&selection, &bundle)?;
        let original = fs::read(&bundle)?;
        assert!(pack_zip(&selection, &bundle).is_err());
        assert_eq!(fs::read(&bundle)?, original);
        let identity = FileIdentity::from_path(&bundle)?;
        verify(&bundle, identity)?;
        let index = Index::open(bundle.clone(), identity)?;
        let listing = index.listing(PathBuf::new(), false)?;
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].name, "tree");
        assert_eq!(index.preview(Path::new("tree/hello.txt"), 3)?, b"fixt");
        let target = root.path().join("destination");
        extract(&bundle, identity, &target)?;
        assert_eq!(fs::read(target.join("tree/hello.txt"))?, b"fixture");
        assert!(target.join("tree/empty").is_dir());
        assert!(extract(&bundle, identity, &target).is_err());

        fs::rename(&bundle, root.path().join("old.zip"))?;
        fs::write(&bundle, b"changed")?;
        assert!(index.preview(Path::new("tree/hello.txt"), 12).is_err());
        assert!(index.listing(PathBuf::new(), false).is_err());
        Ok(())
    }

    #[test]
    fn tar_gz_round_trips_nested_unicode_empty_and_multiple_roots() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let tree = root.path().join("дерево с пробелом");
        fs::create_dir_all(tree.join("вложенная/пустая"))?;
        fs::write(
            tree.join("вложенная/файл.txt"),
            "вложенные данные".as_bytes(),
        )?;
        let outside = root.path().join("внешний файл.txt");
        fs::write(&outside, "второй корень".as_bytes())?;
        let raw_name = std::ffi::OsString::from_vec(vec![b'b', 0xff, b'.', b't', b'x', b't']);
        let raw = root.path().join(&raw_name);
        fs::write(&raw, b"raw unix name")?;
        let selection = [
            (tree.clone(), FileIdentity::from_path(&tree)?),
            (outside.clone(), FileIdentity::from_path(&outside)?),
            (raw.clone(), FileIdentity::from_path(&raw)?),
        ];
        // Extension detection is case-insensitive, like ZIP.
        let archive = root.path().join("АРХИВ.TAR.GZ");
        crate::file_commands::pack(root.path(), &selection, &archive)?;
        let identity = FileIdentity::from_path(&archive)?;
        verify(&archive, identity)?;
        let index = Index::open(archive.clone(), identity)?;
        let listing = index.listing(PathBuf::new(), false)?;
        assert_eq!(listing.entries.len(), 3);
        assert_eq!(
            index.preview(Path::new("дерево с пробелом/вложенная/файл.txt"), 64)?,
            "вложенные данные".as_bytes()
        );
        assert_eq!(index.preview(Path::new(&raw_name), 64)?, b"raw unix name");
        let target = root.path().join("extracted");
        extract(&archive, identity, &target)?;
        assert_eq!(
            fs::read(target.join("дерево с пробелом/вложенная/файл.txt"))?,
            "вложенные данные".as_bytes()
        );
        assert!(target.join("дерево с пробелом/вложенная/пустая").is_dir());
        assert_eq!(
            fs::read(target.join("внешний файл.txt"))?,
            "второй корень".as_bytes()
        );
        assert_eq!(fs::read(target.join(&raw_name))?, b"raw unix name");
        Ok(())
    }

    #[test]
    fn packing_rejects_duplicate_roots_and_output_inside_source() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let first = root.path().join("first");
        let second = root.path().join("second");
        let tree = root.path().join("tree");
        fs::create_dir_all(&first)?;
        fs::create_dir_all(&second)?;
        fs::create_dir_all(&tree)?;
        fs::write(first.join("same"), b"first")?;
        fs::write(second.join("same"), b"second")?;
        fs::write(tree.join("file"), b"tree")?;

        let duplicate = [
            (
                first.join("same"),
                FileIdentity::from_path(&first.join("same"))?,
            ),
            (
                second.join("same"),
                FileIdentity::from_path(&second.join("same"))?,
            ),
        ];
        let tree_selection = [(tree.clone(), FileIdentity::from_path(&tree)?)];
        for (format, target) in [
            (Format::Zip, root.path().join("duplicate.zip")),
            (Format::TarGz, root.path().join("duplicate.tar.gz")),
        ] {
            let result = if format == Format::Zip {
                pack_zip(&duplicate, &target)
            } else {
                pack_tar_gz(&duplicate, &target)
            };
            assert!(result.is_err());
            assert!(!target.exists());

            let inside = tree.join(if format == Format::Zip {
                "inside.zip"
            } else {
                "inside.tar.gz"
            });
            let result = if format == Format::Zip {
                pack_zip(&tree_selection, &inside)
            } else {
                pack_tar_gz(&tree_selection, &inside)
            };
            assert!(result.is_err());
            assert!(!inside.exists());
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_and_overlapping_archive_paths() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let api = Library::open()?;
        for format in [Format::Zip, Format::TarGz] {
            for entries in [
                vec!["../outside"],
                vec!["a/name", "a/./name"],
                vec!["file/child", "file"],
            ] {
                let fixture = tempfile::NamedTempFile::new_in(root.path())?;
                let mut writer = Writer::open(&api, fixture.as_file(), format)?;
                for name in entries {
                    writer.entry(Path::new(name), Some(0))?;
                    writer.end_entry()?;
                }
                writer.close()?;
                let identity = FileIdentity::from_path(fixture.path())?;
                assert!(Index::open(fixture.path().to_owned(), identity).is_err());
            }
        }
        for path in ["/absolute", "C:local", r"nested\name", "nested/../outside"] {
            assert!(safe_path(Path::new(path)).is_err());
        }
        Ok(())
    }

    #[test]
    fn corrupt_gzip_trailers_are_rejected_before_extraction() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("item.txt");
        fs::write(&source, b"archive fixture")?;
        let archive = root.path().join("archive.tar.gz");
        let selection = [(source.clone(), FileIdentity::from_path(&source)?)];
        crate::file_commands::pack(root.path(), &selection, &archive)?;
        verify(&archive, FileIdentity::from_path(&archive)?)?;
        let good = fs::read(&archive)?;
        let target = root.path().join("extracted");
        for field in [8, 4] {
            // CRC32 and ISIZE
            let mut bad = good.clone();
            bad[good.len() - field] ^= 1;
            fs::write(&archive, bad)?;
            let identity = FileIdentity::from_path(&archive)?;
            assert!(verify(&archive, identity).is_err());
            assert!(extract(&archive, identity, &target).is_err());
            assert!(!target.exists());
        }
        Ok(())
    }

    #[test]
    fn zip_without_an_end_record_is_not_a_complete_archive() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("item.txt");
        fs::write(&source, b"archive fixture")?;
        let archive = root.path().join("archive.zip");
        pack_zip(
            &[(source.clone(), FileIdentity::from_path(&source)?)],
            &archive,
        )?;
        let mut bytes = fs::read(&archive)?;
        assert_eq!(&bytes[bytes.len() - 22..][..4], b"PK\x05\x06");
        bytes.truncate(bytes.len() - 22);
        fs::write(&archive, bytes)?;
        let identity = FileIdentity::from_path(&archive)?;
        let target = root.path().join("extracted");
        assert!(verify(&archive, identity).is_err());
        assert!(extract(&archive, identity, &target).is_err());
        assert!(!target.exists());
        Ok(())
    }

    #[test]
    fn packing_rejects_links_and_preserves_existing_targets() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let tree = root.path().join("tree");
        fs::create_dir_all(tree.join("nested"))?;
        fs::write(tree.join("file"), b"original")?;
        std::os::unix::fs::symlink("../file", tree.join("nested/link"))?;
        let selection = [(tree.clone(), FileIdentity::from_path(&tree)?)];

        let zip = root.path().join("tree.zip");
        assert!(pack_zip(&selection, &zip).is_err());
        assert!(!zip.exists());
        let tar_gz = root.path().join("tree.tar.gz");
        assert!(pack_tar_gz(&selection, &tar_gz).is_err());
        assert!(!tar_gz.exists());

        for (target, tar) in [(&zip, false), (&tar_gz, true)] {
            fs::write(target, b"existing archive")?;
            let result = if tar {
                pack_tar_gz(&selection, target)
            } else {
                pack_zip(&selection, target)
            };
            assert!(result.is_err());
            assert_eq!(fs::read(target)?, b"existing archive");
        }
        Ok(())
    }

    #[test]
    fn a_link_in_an_archive_is_never_published() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let bundle = root.path().join("malicious.tar.gz");
        let file = File::create(&bundle)?;
        let api = Library::open()?;
        let mut writer = Writer::open(&api, &file, Format::TarGz)?;
        writer.symlink_entry(Path::new("tree/link"), "file")?;
        writer.end_entry()?;
        writer.close()?;

        let identity = FileIdentity::from_path(&bundle)?;
        let index = Index::open(bundle.clone(), identity)?;
        assert!(index.preview(Path::new("tree/link"), 12).is_err());
        let target = root.path().join("destination");
        assert!(extract(&bundle, identity, &target).is_err());
        assert!(!target.exists());
        Ok(())
    }
}
