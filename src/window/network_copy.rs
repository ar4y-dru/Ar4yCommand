use std::{collections::HashMap, ffi::OsString, io::Read, os::fd::AsRawFd, path::Component};

use rustix::fs::{Mode, OFlags};

use super::{network_download::INFO as COPY_INFO, *};
use crate::files::CopyChoice;
use crate::locations::{REMOTE_IDENTITY_ATTRIBUTES, RemoteIdentity, remote_file_type};

const NO_LINKS: gio::FileQueryInfoFlags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
const COPY_FLAGS: gio::FileCopyFlags = gio::FileCopyFlags::NOFOLLOW_SYMLINKS;
const MAX_TREE_DEPTH: usize = 128;

pub(super) fn accepts_network_copy(source: Option<&Location>, target: Option<&Location>) -> bool {
    source.zip(target).is_some_and(|(source, target)| {
        source != target
            && ((source.is_local_source() && target.is_transfer_remote())
                || (source.is_transfer_remote()
                    && (target.local_path().is_some() || target.is_transfer_remote())))
    })
}

impl Commander {
    pub(super) fn confirm_network_copy(
        self: &Rc<Self>,
        pane: &Panel,
        source: Location,
        target: Location,
    ) {
        let entries = pane.selected_entries();
        if entries.is_empty()
            || entries
                .iter()
                .any(|entry| !matches!(entry.kind, Kind::File | Kind::Directory))
        {
            self.set_status(crate::tr!(
                "Для сетевого копирования выделите файлы или папки."
            ));
            return;
        }
        let directory = match target
            .local_path()
            .map(files::DirectoryIdentity::from_path)
            .transpose()
        {
            Ok(directory) => directory,
            Err(error) => {
                self.set_status(&error.to_string());
                return;
            }
        };
        let detail = crate::trf!(
            "Откуда: {}\nКуда: {}\nПри совпадении имён можно пропустить файл или сохранить обе копии.",
            source.label(),
            target.label(),
        );
        let name = if entries.len() == 1 {
            entries[0].name.clone()
        } else {
            crate::trf!("объектов: {}", entries.len())
        };
        let mut items = Vec::with_capacity(entries.len());
        let mut snapshots = HashMap::new();
        for entry in entries {
            if let Location::Remote(uri) = &entry.location {
                let Some(snapshot) = entry.remote_identity else {
                    self.set_status(crate::tr!("Сервер не сообщил версию выбранного объекта. Обновите панель и выберите его заново."));
                    return;
                };
                snapshots.insert(uri.clone(), snapshot);
            }
            items.push((entry.location, entry.identity));
        }
        let job = Job::NetworkCopy {
            target,
            directory,
            snapshots: Arc::new(snapshots),
            resume: None,
        };
        let weak = Rc::downgrade(self);
        self.confirm(
            &crate::trf!("Копировать по сети — {name}?", name = name),
            &detail,
            if self.copying.get() {
                crate::tr!("В очередь")
            } else {
                crate::tr!("Копировать")
            },
            false,
            true,
            move || {
                if let Some(state) = weak.upgrade() {
                    state.enqueue_copy(job.clone(), items.clone(), &name);
                }
            },
        );
    }
}

struct Staging<'a> {
    folder: gio::File,
    created: Vec<gio::File>,
    cleanup_failed: &'a AtomicBool,
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        for item in self
            .created
            .iter()
            .rev()
            .chain(std::iter::once(&self.folder))
        {
            if let Err(error) = item.delete(gio::Cancellable::NONE) {
                if !error.matches(gio::IOErrorEnum::NotFound) {
                    // One inaccessible item is enough to leave the stage for review.
                    // Don't wait for a failing connection once for each child.
                    self.cleanup_failed.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
    }
}

fn upload_local_file(
    path: &Path,
    target: &gio::File,
    info: &gio::FileInfo,
    progress: &JobProgress,
    staging: &mut Staging<'_>,
) -> Result<(), String> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| error.to_string())?;
    let mut source = fs::File::from(fd);
    let metadata = source.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || Some(metadata.len()) != network_download::regular_size(info) {
        return Err(crate::tr!("Исходный файл изменился во время копирования.").into());
    }
    let identity = files::FileIdentity::from_metadata(&metadata);
    identity.verify(path).map_err(|error| error.to_string())?;
    // The local path may refer to a directory descriptor in this process only.
    let cancellable = Some(&progress.cancellable);
    let output = target
        .create(gio::FileCreateFlags::NONE, cancellable)
        .map_err(|error| error.to_string())?;
    staging.created.push(target.clone());
    let mut buffer = vec![0; 256 * 1024];
    if let Some(file) = progress.file.lock().unwrap().as_mut() {
        file.total = metadata.len();
    }
    let mut copied = 0;
    while copied < metadata.len() {
        if progress.interrupted() {
            return Err(crate::tr!("Копирование отменено.").into());
        }
        progress
            .cancellable
            .set_error_if_cancelled()
            .map_err(|error| error.to_string())?;
        let remaining = (metadata.len() - copied).min(buffer.len() as u64) as usize;
        let size = source
            .read(&mut buffer[..remaining])
            .map_err(|error| error.to_string())?;
        if size == 0 {
            return Err(crate::tr!("Исходный файл изменился во время копирования.").into());
        }
        let (written, error) = output
            .write_all(&buffer[..size], cancellable)
            .map_err(|error| error.to_string())?;
        if let Some(error) = error {
            return Err(error.to_string());
        }
        if written != size {
            return Err(crate::tr!("Сервер не подтвердил запись всего блока.").into());
        }
        copied += size as u64;
        progress.update_bytes(copied, None);
    }
    output
        .close(cancellable)
        .map_err(|error| error.to_string())?;
    files::verify_copied_file(&source, &metadata, copied).map_err(|error| error.to_string())?;
    identity.verify(path).map_err(|error| error.to_string())
}

fn stage_tree(
    source: &gio::File,
    target: &gio::File,
    info: &gio::FileInfo,
    depth: usize,
    progress: &JobProgress,
    staging: &mut Staging<'_>,
) -> Result<(), String> {
    if progress.interrupted() {
        return Err(crate::tr!("Копирование отменено.").into());
    }
    let cancellable = Some(&progress.cancellable);
    if depth > MAX_TREE_DEPTH {
        return Err(crate::trf!(
            "Глубина вложенности превышает {MAX_TREE_DEPTH}.",
            MAX_TREE_DEPTH = MAX_TREE_DEPTH
        ));
    }
    match remote_file_type(info) {
        gio::FileType::Directory => {
            // Hold local directories open so a rename or symlink swap cannot redirect traversal.
            let directory = source
                .path()
                .map(|path| {
                    rustix::fs::open(
                        path,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                })
                .transpose()
                .map_err(|error| error.to_string())?;
            if directory.is_none()
                && source.query_file_type(NO_LINKS, cancellable) != gio::FileType::Directory
            {
                return Err(
                    crate::tr!("Исходная папка больше недоступна или её тип изменился.").into(),
                );
            }
            let pinned = directory
                .as_ref()
                .map(|fd| gio::File::for_path(format!("/proc/self/fd/{}", fd.as_raw_fd())));
            let source = pinned.as_ref().unwrap_or(source);
            target
                .make_directory(cancellable)
                .map_err(|error| error.to_string())?;
            staging.created.push(target.clone());
            let children = source
                .enumerate_children(COPY_INFO, NO_LINKS, cancellable)
                .map_err(|error| error.to_string())?;
            while let Some(child) = children
                .next_file(cancellable)
                .map_err(|error| error.to_string())?
            {
                let name = child.name();
                if !matches!(
                    name.components().next(),
                    Some(Component::Normal(component)) if component == name.as_os_str()
                ) {
                    return Err(crate::tr!("В сетевой папке обнаружено недопустимое имя.").into());
                }
                stage_tree(
                    &source.child(&name),
                    &target.child(&name),
                    &child,
                    depth + 1,
                    progress,
                    staging,
                )?;
            }
        }
        gio::FileType::Regular => {
            let expected = network_download::regular_size(info)
                .ok_or(crate::tr!("Не удалось определить размер исходного файла."))?;
            progress.file.lock().unwrap().replace(FileProgress {
                name: source
                    .basename()
                    .map_or_else(String::new, |name| files::display(name.as_os_str())),
                copied: 0,
                total: expected,
            });
            if let Some(path) = source.path() {
                upload_local_file(&path, target, info, progress, staging)?;
            } else {
                staging.created.push(target.clone());
                source
                    .copy(
                        target,
                        COPY_FLAGS,
                        cancellable,
                        Some(&mut |copied, total| {
                            if progress.interrupted() {
                                return;
                            }
                            progress.update_bytes(
                                copied.max(0) as u64,
                                (total > 0).then_some(total as u64),
                            );
                        }),
                    )
                    .map_err(|error| error.to_string())?;
                network_download::verify_source(source, info, &progress.cancellable)?;
            }
            let output = target
                .query_info(
                    "standard::type,standard::is-symlink,standard::size",
                    NO_LINKS,
                    cancellable,
                )
                .map_err(|error| error.to_string())?;
            if network_download::regular_size(&output) != Some(expected) {
                return Err(crate::tr!("Размер записанного файла не совпал с исходным.").into());
            }
            progress.staged_files.fetch_add(1, Ordering::Relaxed);
        }
        _ => {
            let name = staging
                .folder
                .child("item")
                .relative_path(target)
                .or_else(|| source.basename())
                .unwrap_or_default();
            return Err(crate::trf!(
                "{} — символические ссылки и специальные файлы нельзя копировать через сетевое расположение.",
                files::display(name.as_os_str()),
            ));
        }
    }
    Ok(())
}

pub(super) fn copy(
    source: &Location,
    source_identity: Option<files::FileIdentity>,
    remote_identity: Option<&RemoteIdentity>,
    target: &Location,
    directory: Option<files::DirectoryIdentity>,
    resume: Option<super::network_download::Partial>,
    progress: &JobProgress,
) -> Result<bool, String> {
    if source.is_transfer_remote() && remote_identity.is_none() {
        return Err(crate::tr!(
            "Версия сетевого объекта не сохранена. Обновите панель и выберите его заново."
        )
        .into());
    }
    let verify_target = || {
        if let (Some(path), Some(identity)) = (target.local_path(), directory) {
            identity.verify(path).map_err(|error| error.to_string())?;
        }
        Ok::<(), String>(())
    };
    verify_target()?;
    let source_file = source.file().ok_or(crate::tr!(
        "Операция доступна только для локальных и сетевых GIO-расположений."
    ))?;
    let target_file = target.file().ok_or(crate::tr!(
        "Операция доступна только для локальных и сетевых GIO-расположений."
    ))?;
    let name = source_file
        .basename()
        .ok_or(crate::tr!("У файла отсутствует имя."))?;
    let name = name
        .file_name()
        .ok_or(crate::tr!("У файла недопустимое имя."))?;
    let mut destination = target_file.child(name);
    if source_file.equal(&destination)
        || target_file.has_prefix(&source_file)
        || target_file.equal(&source_file)
    {
        return Err(
            crate::tr!("Нельзя скопировать объект в него самого или во вложенную папку.").into(),
        );
    }
    let cancellable = Some(&progress.cancellable);
    if let (Some(path), Some(identity)) = (source.local_path(), source_identity) {
        identity.verify(path).map_err(|error| error.to_string())?;
    }
    let attributes = if remote_identity.is_some() {
        REMOTE_IDENTITY_ATTRIBUTES
    } else {
        COPY_INFO
    };
    let info = match source_file.query_info(attributes, NO_LINKS, cancellable) {
        Ok(info) => info,
        Err(error) => {
            if !progress.cancelled.load(Ordering::Relaxed) {
                *progress.partial_download.lock().unwrap() = resume;
            }
            return Err(error.to_string());
        }
    };
    if let Some(identity) = remote_identity {
        identity.verify_info(&info)?;
    }
    // Once the selected version has been verified, keep all the metadata
    // available through the same direct lookup for the publication check.
    let transfer_identity = remote_identity.and_then(|_| RemoteIdentity::capture(&info));
    if source.is_transfer_remote() {
        if let (Some(target), Some(directory)) = (target.local_path(), directory) {
            if resume.is_some() || remote_file_type(&info) == gio::FileType::Regular {
                return super::network_download::copy(
                    &source_file,
                    target,
                    directory,
                    &info,
                    resume,
                    progress,
                );
            }
        }
    }
    if resume.is_some() {
        return Err(crate::tr!("Параметры сохранённого сетевого задания изменились.").into());
    }
    let mut staging = None;
    let mut keep_both = false;
    let mut number = 1;
    loop {
        if progress.interrupted() {
            return Err(crate::tr!("Копирование отменено.").into());
        }
        verify_target()?;
        let exists = match destination.query_info("standard::type", NO_LINKS, cancellable) {
            Ok(_) => true,
            Err(error) if error.matches(gio::IOErrorEnum::NotFound) => false,
            Err(error) => return Err(error.to_string()),
        };
        if exists {
            if !keep_both {
                let choice = progress.resolve_conflict(files::CopyConflict {
                    destination: destination
                        .path()
                        .unwrap_or_else(|| PathBuf::from(destination.uri().as_str())),
                    can_replace: false,
                    remember: true,
                });
                match choice {
                    CopyChoice::Skip => return Ok(false),
                    CopyChoice::KeepBoth => keep_both = true,
                    CopyChoice::Cancel => return Err(crate::tr!("Копирование отменено.").into()),
                    CopyChoice::Replace => {
                        return Err(crate::tr!("Замена при сетевом копировании недоступна.").into());
                    }
                }
            }
            let original = Path::new(name);
            let folder = remote_file_type(&info) == gio::FileType::Directory;
            let mut alternate = OsString::from(if folder {
                name
            } else {
                original.file_stem().unwrap_or(name)
            });
            alternate.push(crate::trf!(" (копия {number})", number = number));
            if let Some(extension) = original.extension().filter(|_| !folder) {
                alternate.push(".");
                alternate.push(extension);
            }
            destination = target_file.child(alternate);
            number += 1;
            continue;
        }
        if staging.is_none() {
            if let (Some(path), Some(identity)) = (source.local_path(), source_identity) {
                identity.verify(path).map_err(|error| error.to_string())?;
            }
            let folder = target_file.child(format!(".ar4y-copy-{}", glib::uuid_string_random()));
            progress
                .record_stage(recovery::Stage::new(&folder))
                .map_err(|error| error.to_string())?;
            if let Err(error) = folder.make_directory(cancellable) {
                // With a lost connection the server may have created it even if
                // no reply arrived. Do not try to delete an unconfirmed directory.
                if !error.matches(gio::IOErrorEnum::Exists) {
                    progress
                        .remote_cleanup_failed
                        .store(true, Ordering::Relaxed);
                }
                return Err(error.to_string());
            }
            let mut staged = Staging {
                folder,
                created: Vec::new(),
                cleanup_failed: &progress.remote_cleanup_failed,
            };
            let item = staged.folder.child("item");
            stage_tree(&source_file, &item, &info, 0, progress, &mut staged)?;
            staging = Some(staged);
        }
        let staged = staging.as_ref().expect("copy staged");
        if progress.interrupted() {
            return Err(crate::tr!("Копирование отменено.").into());
        }
        if let (Some(path), Some(identity)) = (source.local_path(), source_identity) {
            identity.verify(path).map_err(|error| error.to_string())?;
        }
        if let Some(identity) = transfer_identity.as_ref().or(remote_identity) {
            identity.verify(&source_file, &progress.cancellable)?;
        }
        verify_target()?;
        match staged.folder.child("item").move_(
            &destination,
            COPY_FLAGS | gio::FileCopyFlags::NO_FALLBACK_FOR_MOVE,
            cancellable,
            None,
        ) {
            Ok(()) => {
                staging.as_mut().expect("copy staged").created.clear();
                return Ok(true);
            }
            Err(error) if error.matches(gio::IOErrorEnum::Exists) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_both_files_and_removes_the_staging_directory() {
        let stage = tempfile::tempdir().unwrap();
        let source = stage.path().join("test.txt");
        let target = stage.path().join("destination");
        fs::create_dir(&target).unwrap();
        fs::write(&source, "incoming").unwrap();
        fs::write(target.join("test.txt"), "existing").unwrap();
        let progress = JobProgress::default();
        progress
            .policy
            .lock()
            .unwrap()
            .replace(CopyChoice::KeepBoth);
        assert!(
            copy(
                &Location::Local(source),
                None,
                None,
                &Location::Local(target.clone()),
                Some(files::DirectoryIdentity::from_path(&target).unwrap()),
                None,
                &progress,
            )
            .unwrap()
        );
        assert_eq!(fs::read(target.join("test.txt")).unwrap(), b"existing");
        assert_eq!(
            fs::read(target.join("test (копия 1).txt")).unwrap(),
            b"incoming"
        );
        assert_eq!(fs::read_dir(target).unwrap().count(), 2);
    }

    #[test]
    fn publishes_tree_with_empty_directories_and_rejects_symlinks() {
        let stage = tempfile::tempdir().unwrap();
        let source = stage.path().join("tree");
        let target = stage.path().join("destination");
        fs::create_dir_all(source.join("nested/empty")).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("nested/content"), "fixture").unwrap();
        let destination = Location::Local(target.clone());
        let origin = Location::Local(source.clone());
        let directory = Some(files::DirectoryIdentity::from_path(&target).unwrap());
        let progress = JobProgress::default();
        assert!(
            copy(
                &origin,
                None,
                None,
                &destination,
                directory,
                None,
                &progress
            )
            .unwrap()
        );
        assert!(target.join("tree/nested/empty").is_dir());
        assert_eq!(
            fs::read(target.join("tree/nested/content")).unwrap(),
            b"fixture"
        );
        assert_eq!(progress.staged_files.load(Ordering::Relaxed), 1);
        std::os::unix::fs::symlink(&target, source.join("link")).unwrap();
        progress
            .policy
            .lock()
            .unwrap()
            .replace(CopyChoice::KeepBoth);
        assert!(
            copy(
                &origin,
                None,
                None,
                &destination,
                directory,
                None,
                &progress
            )
            .is_err()
        );
        assert_eq!(fs::read_dir(target).unwrap().count(), 1);
    }

    #[test]
    fn copy_rejects_a_replaced_selection_before_writing() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("file");
        let replacement = fixture.path().join("replacement");
        let target = fixture.path().join("destination");
        fs::create_dir(&target).unwrap();
        fs::write(&source, "before").unwrap();
        let original = gio::File::for_path(&source)
            .query_info(REMOTE_IDENTITY_ATTRIBUTES, NO_LINKS, gio::Cancellable::NONE)
            .unwrap();
        let selected = RemoteIdentity::capture(&original).unwrap();
        fs::write(&replacement, "change").unwrap();
        fs::rename(replacement, &source).unwrap();
        let directory = Some(files::DirectoryIdentity::from_path(&target).unwrap());
        let error = copy(
            &Location::Local(source),
            None,
            Some(&selected),
            &Location::Local(target.clone()),
            directory,
            None,
            &JobProgress::default(),
        )
        .unwrap_err();
        assert!(error.contains("Обновите панель"));
        assert_eq!(fs::read_dir(target).unwrap().count(), 0);
    }

    #[test]
    fn retries_only_failed_items_after_the_queue_continues() {
        let stage = tempfile::tempdir().unwrap();
        let target = stage.path().join("destination");
        let missing = stage.path().join("missing");
        let good = stage.path().join("good");
        fs::create_dir(&target).unwrap();
        fs::write(&good, "ok").unwrap();
        let job = Job::NetworkCopy {
            target: Location::Local(target.clone()),
            directory: Some(files::DirectoryIdentity::from_path(&target).unwrap()),
            snapshots: Default::default(),
            resume: None,
        };
        let report = run_all(
            job.clone(),
            vec![
                (Location::Local(missing.clone()), None),
                (Location::Local(good), None),
            ],
            &JobProgress::default(),
        );
        assert_eq!((report.done, report.failures.len()), (1, 1));
        fs::write(missing, "ready").unwrap();
        let retried = run_all(
            job,
            report
                .failures
                .into_iter()
                .map(|failure| failure.item)
                .collect(),
            &JobProgress::default(),
        );
        assert_eq!((retried.done, retried.failures.len()), (1, 0));
        assert_eq!(fs::read(target.join("missing")).unwrap(), b"ready");
    }
}
