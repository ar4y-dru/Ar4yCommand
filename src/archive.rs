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
};
use native::{Header, Kind, Library, Reader, Zip};

const MAX_ENTRIES: usize = 50_000;
const MAX_NAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_EXPANDED: u64 = 1 << 40;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn supported(path: &Path) -> bool {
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
struct Item {
    kind: Kind,
    size: Option<u64>,
    explicit: bool,
}

#[derive(Debug)]
pub struct Index {
    path: PathBuf,
    identity: FileIdentity,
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

impl Index {
    pub fn open(path: PathBuf, identity: FileIdentity) -> io::Result<Arc<Self>> {
        let api = Library::open()?;
        let mut reader = open_reader(&api, &path, identity)?;
        let mut entries = BTreeMap::<PathBuf, Item>::new();
        let mut bytes = 0;
        let mut count = 0;
        while let Some(Header { name, kind, size }) = reader.next_header()? {
            count += 1;
            if count > MAX_ENTRIES {
                return Err(invalid(crate::tr!("В архиве слишком много объектов.")));
            }
            let name = safe_path(&name)?;
            if name.as_os_str().is_empty() {
                if kind != Kind::Directory {
                    return Err(invalid(crate::tr!("Недопустимая запись корня архива.")));
                }
                continue;
            }
            let entry = Item {
                kind,
                size,
                explicit: true,
            };
            if let Some(old) = entries.insert(name.clone(), entry) {
                if old.explicit || kind != Kind::Directory {
                    return Err(invalid(crate::tr!(
                        "В архиве повторяется путь или конфликтуют типы объектов."
                    )));
                }
            } else {
                bytes += name.as_os_str().len();
            }
            for parent in name
                .ancestors()
                .skip(1)
                .take_while(|p| !p.as_os_str().is_empty())
            {
                if let Some(old) = entries.get(parent) {
                    if old.kind != Kind::Directory {
                        return Err(invalid(crate::tr!("В архиве конфликтуют типы объектов.")));
                    }
                    break;
                }
                entries.insert(
                    parent.to_owned(),
                    Item {
                        kind: Kind::Directory,
                        size: None,
                        explicit: false,
                    },
                );
                bytes += parent.as_os_str().len();
            }
            if entries.len() > MAX_ENTRIES || bytes > MAX_NAME_BYTES {
                return Err(invalid(crate::tr!("Список объектов архива слишком велик.")));
            }
        }
        same_file(&reader.file, identity)?;
        identity.verify(&path)?;
        Ok(Arc::new(Self {
            path,
            identity,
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
        let api = Library::open()?;
        let mut reader = open_reader(&api, &self.path, self.identity)?;
        while let Some(header) = reader.next_header()? {
            if safe_path(&header.name)? == path && header.kind == Kind::Regular {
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
            verify_gzip(&self.path, self.identity, cancel)?;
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
            if header.kind != Kind::Regular {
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
                MAX_EXPANDED - extracted,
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

fn verify_gzip(path: &Path, identity: FileIdentity, cancel: &dyn Fn() -> bool) -> io::Result<()> {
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
            MAX_EXPANDED,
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
    verify_gzip(path, identity, &|| false)?;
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
        if header.kind == Kind::Regular {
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
    let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let directory = DirectoryIdentity::from_path(parent)?;
    let stage = Index::open(path.to_owned(), identity)?.stage(
        Path::new(""),
        parent,
        &|| false,
        &mut |_, _, _| (),
        None,
    )?;
    directory.verify(parent)?;
    files::publish(&stage.path().join("item"), target)
}

pub fn pack_zip(selected: &[Selected], target: &Path) -> io::Result<()> {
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
    let stage = tempfile::Builder::new()
        .prefix(".ar4y-zip-")
        .tempfile_in(parent)?;
    let metadata = stage.as_file().metadata()?;
    let mut writer = Zip::open(&api, stage.as_file())?;
    let mut count = 0;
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
        add_zip(
            &mut writer,
            &fd,
            Path::new(name),
            Path::new(name),
            Some(*expected),
            &mut vec![(metadata.dev(), metadata.ino())],
            &mut count,
        )?;
    }
    writer.close()?;
    directory.verify(parent)?;
    FileIdentity::from_metadata(&stage.as_file().metadata()?).verify(stage.path())?;
    files::publish_copy(stage.path(), target, files::publish)
}

fn add_zip(
    zip: &mut Zip<'_>,
    parent: &impl std::os::fd::AsFd,
    name: &Path,
    path: &Path,
    expected: Option<FileIdentity>,
    ancestors: &mut Vec<(u64, u64)>,
    count: &mut usize,
) -> io::Result<()> {
    safe_path(path)?;
    *count += 1;
    if *count > MAX_ENTRIES {
        return Err(invalid(crate::tr!(
            "Слишком много объектов для одного ZIP-архива."
        )));
    }
    let stat = rx::statat(parent, name, rx::AtFlags::SYMLINK_NOFOLLOW)?;
    if !matches!(
        rx::FileType::from_raw_mode(stat.st_mode),
        rx::FileType::RegularFile | rx::FileType::Directory
    ) {
        return Err(invalid(crate::tr!(
            "В ZIP можно упаковать только обычные файлы и папки."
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
        zip.entry(path, None)?;
        zip.end_entry()?;
        ancestors.push(id);
        for entry in rx::Dir::read_from(&input)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            let name = Path::new(OsStr::from_bytes(name));
            add_zip(zip, &input, name, &path.join(name), None, ancestors, count)?;
        }
        ancestors.pop();
    } else if metadata.is_file() {
        zip.entry(path, Some(metadata.len()))?;
        transfer(
            &mut input,
            zip,
            Some(metadata.len()),
            MAX_EXPANDED,
            &|| false,
            |_| (),
        )?;
        zip.end_entry()?;
    } else {
        return Err(invalid(crate::tr!("Тип исходного объекта изменился.")));
    }
    same_file(&input, identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_lists_folders_previews_and_extracts_without_replacing() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("tree");
        fs::create_dir_all(source.join("empty"))?;
        fs::write(source.join("hello.txt"), b"fixture")?;
        let bundle = root.path().join("bundle.zip");
        let selection = [(source.clone(), FileIdentity::from_path(&source)?)];
        pack_zip(&selection, &bundle)?;
        assert!(pack_zip(&selection, &bundle).is_err());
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
    fn rejects_invalid_and_overlapping_archive_paths() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let api = Library::open()?;
        for entries in [
            vec!["../outside"],
            vec!["a/name", "a/./name"],
            vec!["file/child", "file"],
        ] {
            let fixture = tempfile::NamedTempFile::new_in(root.path())?;
            let mut zip = Zip::open(&api, fixture.as_file())?;
            for name in entries {
                zip.entry(Path::new(name), Some(0))?;
                zip.end_entry()?;
            }
            zip.close()?;
            let identity = FileIdentity::from_path(fixture.path())?;
            assert!(Index::open(fixture.path().to_owned(), identity).is_err());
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
    fn a_link_in_an_archive_is_never_published() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let tree = root.path().join("tree");
        fs::create_dir(&tree)?;
        fs::write(tree.join("file"), b"original")?;
        std::os::unix::fs::symlink("file", tree.join("link"))?;
        let bundle = root.path().join("tree.tar.gz");
        let selection = [(tree.clone(), FileIdentity::from_path(&tree)?)];
        crate::file_commands::pack(root.path(), &selection, &bundle)?;
        let identity = FileIdentity::from_path(&bundle)?;
        let index = Index::open(bundle.clone(), identity)?;
        assert!(index.preview(Path::new("tree/link"), 12).is_err());
        let target = root.path().join("destination");
        assert!(extract(&bundle, identity, &target).is_err());
        assert!(!target.exists());
        assert!(pack_zip(&selection, &root.path().join("no-links.zip")).is_err());
        assert!(!root.path().join("no-links.zip").exists());
        Ok(())
    }
}
