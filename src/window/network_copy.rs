use std::{ffi::OsString, io::Read, os::fd::AsRawFd, path::Component};

use rustix::fs::{Mode, OFlags};

use super::*;
use crate::files::CopyChoice;

const NO_LINKS: gio::FileQueryInfoFlags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
const COPY_FLAGS: gio::FileCopyFlags = gio::FileCopyFlags::NOFOLLOW_SYMLINKS;
const COPY_INFO: &str = "standard::name,standard::type,standard::size";
const MAX_TREE_DEPTH: usize = 128;

pub(super) fn accepts_network_copy(source: Option<&Location>, target: Option<&Location>) -> bool {
    match (source, target) {
        (Some(Location::Local(_)), Some(remote)) | (Some(remote), Some(Location::Local(_))) => {
            remote.is_transfer_remote()
        }
        _ => false,
    }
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
            self.set_status("Для сетевого копирования выделите файлы или папки.");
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
        let detail = format!(
            "Откуда: {}\nКуда: {}\nПри совпадении имён можно пропустить файл или сохранить обе копии.",
            source.label(),
            target.label(),
        );
        let name = if entries.len() == 1 {
            entries[0].name.clone()
        } else {
            format!("объектов: {}", entries.len())
        };
        let items: Vec<_> = entries
            .into_iter()
            .map(|entry| (entry.location, entry.identity))
            .collect();
        let job = Job::NetworkCopy { target, directory };
        let weak = Rc::downgrade(self);
        self.confirm(
            &format!("Копировать по сети — {name}?"),
            &detail,
            if self.copying.get() {
                "В очередь"
            } else {
                "Копировать"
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

struct Staging {
    folder: gio::File,
    created: Vec<gio::File>,
}

impl Drop for Staging {
    fn drop(&mut self) {
        for item in self.created.iter().rev() {
            let _ = item.delete(gio::Cancellable::NONE);
        }
        let _ = self.folder.delete(gio::Cancellable::NONE);
    }
}

fn upload_local_file(
    path: &Path,
    target: &gio::File,
    progress: &JobProgress,
    staging: &mut Staging,
) -> Result<(), String> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| error.to_string())?;
    let mut source = fs::File::from(fd);
    let metadata = source.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("Тип исходного файла изменился во время копирования.".into());
    }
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
    loop {
        progress
            .cancellable
            .set_error_if_cancelled()
            .map_err(|error| error.to_string())?;
        let size = source
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if size == 0 {
            break;
        }
        let (_, error) = output
            .write_all(&buffer[..size], cancellable)
            .map_err(|error| error.to_string())?;
        if let Some(error) = error {
            return Err(error.to_string());
        }
        if let Some(file) = progress.file.lock().unwrap().as_mut() {
            file.copied += size as u64;
        }
    }
    output.close(cancellable).map_err(|error| error.to_string())
}

fn stage_tree(
    source: &gio::File,
    target: &gio::File,
    info: &gio::FileInfo,
    depth: usize,
    progress: &JobProgress,
    staging: &mut Staging,
) -> Result<(), String> {
    let cancellable = Some(&progress.cancellable);
    if depth > MAX_TREE_DEPTH {
        return Err(format!("Глубина вложенности превышает {MAX_TREE_DEPTH}."));
    }
    match info.file_type() {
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
                return Err("Исходная папка больше недоступна или её тип изменился.".into());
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
                    return Err("В сетевой папке обнаружено недопустимое имя.".into());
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
            progress.file.lock().unwrap().replace(FileProgress {
                name: source
                    .basename()
                    .map_or_else(String::new, |name| files::display(name.as_os_str())),
                copied: 0,
                total: info.size().max(0) as u64,
            });
            if let Some(path) = source.path() {
                upload_local_file(&path, target, progress, staging)?;
            } else {
                staging.created.push(target.clone());
                source
                    .copy(
                        target,
                        COPY_FLAGS,
                        cancellable,
                        Some(&mut |copied, total| {
                            if let Some(file) = progress.file.lock().unwrap().as_mut() {
                                file.copied = copied.max(0) as u64;
                                if total > 0 {
                                    file.total = total as u64;
                                }
                            }
                        }),
                    )
                    .map_err(|error| error.to_string())?;
            }
            if target.query_file_type(NO_LINKS, cancellable) != gio::FileType::Regular {
                return Err("Тип исходного файла изменился во время копирования.".into());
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
            return Err(format!(
                "{} — символические ссылки и специальные файлы нельзя копировать через SMB или SFTP.",
                files::display(name.as_os_str()),
            ));
        }
    }
    Ok(())
}

pub(super) fn copy(
    source: &Location,
    source_identity: Option<files::FileIdentity>,
    target: &Location,
    directory: Option<files::DirectoryIdentity>,
    progress: &JobProgress,
) -> Result<bool, String> {
    let verify_target = || {
        if let (Some(path), Some(identity)) = (target.local_path(), directory) {
            identity.verify(path).map_err(|error| error.to_string())?;
        }
        Ok::<(), String>(())
    };
    verify_target()?;
    let source_file = source.file();
    let target_file = target.file();
    let name = source_file.basename().ok_or("У файла отсутствует имя.")?;
    let name = name.file_name().ok_or("У файла недопустимое имя.")?;
    let mut destination = target_file.child(name);
    let cancellable = Some(&progress.cancellable);
    if let (Some(path), Some(identity)) = (source.local_path(), source_identity) {
        identity.verify(path).map_err(|error| error.to_string())?;
    }
    let info = source_file
        .query_info(COPY_INFO, NO_LINKS, cancellable)
        .map_err(|error| error.to_string())?;
    let mut staging = None;
    let mut keep_both = false;
    let mut number = 1;
    loop {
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
                });
                match choice {
                    CopyChoice::Skip => return Ok(false),
                    CopyChoice::KeepBoth => keep_both = true,
                    CopyChoice::Cancel => return Err("Копирование отменено.".into()),
                    CopyChoice::Replace => {
                        return Err("Замена при сетевом копировании недоступна.".into());
                    }
                }
            }
            let original = Path::new(name);
            let folder = info.file_type() == gio::FileType::Directory;
            let mut alternate = OsString::from(if folder {
                name
            } else {
                original.file_stem().unwrap_or(name)
            });
            alternate.push(format!(" (копия {number})"));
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
            folder
                .make_directory(cancellable)
                .map_err(|error| error.to_string())?;
            let mut staged = Staging {
                folder,
                created: Vec::new(),
            };
            let item = staged.folder.child("item");
            stage_tree(&source_file, &item, &info, 0, progress, &mut staged)?;
            staging = Some(staged);
        }
        let staged = staging.as_ref().expect("copy staged");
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
                &Location::Local(target.clone()),
                Some(files::DirectoryIdentity::from_path(&target).unwrap()),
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
        assert!(copy(&origin, None, &destination, directory, &progress).unwrap());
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
        assert!(copy(&origin, None, &destination, directory, &progress).is_err());
        assert_eq!(fs::read_dir(target).unwrap().count(), 1);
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
            report.failures.into_iter().map(|(item, _)| item).collect(),
            &JobProgress::default(),
        );
        assert_eq!((retried.done, retried.failures.len()), (1, 0));
        assert_eq!(fs::read(target.join("missing")).unwrap(), b"ready");
    }
}
