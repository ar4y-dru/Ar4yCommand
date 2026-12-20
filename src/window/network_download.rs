use std::io::{self, Read, Seek, SeekFrom, Write};

use super::*;
use crate::files::{CopyChoice, CopyConflict, DirectoryIdentity, FileIdentity};
use crate::locations::{REMOTE_IDENTITY_ATTRIBUTES, RemoteIdentity, remote_file_type};

pub(super) const INFO: &str = concat!(
    "standard::name,standard::type,standard::is-symlink,standard::size,etag::value,",
    "time::modified,time::modified-usec,time::modified-nsec,",
    "time::changed,time::changed-usec,time::changed-nsec",
);
const NO_LINKS: gio::FileQueryInfoFlags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;

pub(super) fn regular_size(info: &gio::FileInfo) -> Option<u64> {
    (remote_file_type(info) == gio::FileType::Regular
        && info.attribute_type("standard::size") == gio::FileAttributeType::Uint64)
        .then(|| u64::try_from(info.size()).ok())
        .flatten()
}

pub(super) fn verify_source(
    source: &gio::File,
    before: &gio::FileInfo,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let expected =
        regular_size(before).ok_or(crate::tr!("Сервер не сообщил размер обычного файла."))?;
    let actual = source
        .query_info(REMOTE_IDENTITY_ATTRIBUTES, NO_LINKS, Some(cancel))
        .map_err(|error| error.to_string())?;
    let unchanged = [
        "etag::value",
        "time::modified",
        "time::modified-usec",
        "time::modified-nsec",
        "time::changed",
        "time::changed-usec",
        "time::changed-nsec",
    ]
    .iter()
    .all(|&key| {
        !before.has_attribute(key)
            || before.attribute_as_string(key) == actual.attribute_as_string(key)
    });
    if regular_size(&actual) != Some(expected)
        || !unchanged
        || RemoteIdentity::capture(before)
            .is_some_and(|identity| identity.verify_info(&actual).is_err())
    {
        return Err(crate::tr!("Сетевой файл изменился во время копирования.").into());
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Stamp {
    size: u64,
    etag: glib::GString,
}

impl Stamp {
    fn get(info: &gio::FileInfo) -> Option<Self> {
        if info.has_attribute("etag::value") {
            Some(Self {
                size: regular_size(info)?,
                etag: info.etag().filter(|s| !s.is_empty())?,
            })
        } else {
            None
        }
    }
}

pub(super) struct Partial {
    stage: tempfile::NamedTempFile,
    identity: FileIdentity,
    stamp: Stamp,
    bytes: u64,
}

impl Partial {
    fn verify(&self) -> Result<(), String> {
        let meta = self
            .stage
            .as_file()
            .metadata()
            .map_err(|error| error.to_string())?;
        if meta.len() != self.bytes || FileIdentity::from_metadata(&meta) != self.identity {
            return Err(
                crate::tr!("Временный файл изменился. Повторите копирование с начала.").into(),
            );
        }
        self.identity
            .verify(self.stage.path())
            .map_err(|error| error.to_string())
    }
}

enum PumpError {
    Input(String),
    Output(io::Error),
    Interrupted,
    Length,
}

fn pump(
    mut input: impl FnMut(&mut [u8]) -> Result<usize, String>,
    output: &mut impl Write,
    bytes: &mut u64,
    total: Option<u64>,
    progress: &JobProgress,
) -> Result<(), PumpError> {
    let mut buffer = vec![0; 256 * 1024];
    loop {
        if progress.interrupted() {
            return Err(PumpError::Interrupted);
        }
        let n = input(&mut buffer).map_err(PumpError::Input)?;
        if n == 0 {
            return if total.is_none_or(|total| total == *bytes) {
                Ok(())
            } else {
                Err(PumpError::Length)
            };
        }
        let next = bytes
            .checked_add(n as u64)
            .filter(|n| total.is_none_or(|total| *n <= total))
            .ok_or(PumpError::Length)?;
        output.write_all(&buffer[..n]).map_err(PumpError::Output)?;
        *bytes = next;
        progress.update_bytes(*bytes, None);
    }
}

fn same_prefix(
    input: &gio::FileInputStream,
    stage: &mut fs::File,
    offset: u64,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let size = offset.min(64 * 1024) as usize;
    let begin = offset - size as u64;
    let mut remote = vec![0; size];
    let mut local = vec![0; size];
    input
        .seek(begin as i64, glib::SeekType::Set, Some(cancel))
        .map_err(|error| error.to_string())?;
    let (read, error) = input
        .read_all(&mut remote, Some(cancel))
        .map_err(|error| error.to_string())?;
    if let Some(error) = error {
        return Err(error.to_string());
    }
    stage
        .seek(SeekFrom::Start(begin))
        .and_then(|_| stage.read_exact(&mut local))
        .map_err(|error| error.to_string())?;
    if read != size || remote != local {
        return Err(crate::tr!(
            "Содержимое сетевого файла изменилось. Повторите копирование с начала."
        )
        .into());
    }
    if input.tell() != offset as i64 {
        return Err(crate::tr!("Сервер не поддерживает переход к сохранённой позиции.").into());
    }
    Ok(())
}

pub(super) fn copy(
    source: &gio::File,
    target: &Path,
    directory: DirectoryIdentity,
    info: &gio::FileInfo,
    resume: Option<Partial>,
    progress: &JobProgress,
) -> Result<bool, String> {
    if remote_file_type(info) != gio::FileType::Regular {
        return Err(crate::tr!("Тип сетевого файла изменился.").into());
    }
    directory
        .verify(target)
        .map_err(|error| error.to_string())?;
    let target = target.canonicalize().map_err(|error| error.to_string())?;
    directory
        .verify(&target)
        .map_err(|error| error.to_string())?;
    let name = source
        .basename()
        .ok_or(crate::tr!("У файла отсутствует имя."))?;
    if !matches!(name.components().next(), Some(std::path::Component::Normal(component)) if component == name.as_os_str())
    {
        return Err(crate::tr!("Недопустимое имя сетевого файла.").into());
    }
    let cancellable = Some(&progress.cancellable);
    let stamp = Stamp::get(info);
    let total = regular_size(info).ok_or(crate::tr!(
        "Сервер не сообщил размер файла. Копирование не начато."
    ))?;
    let mut number = 1;
    let mut keep = false;
    let mut destination = target.join(&name);
    let mut staged = None;
    let mut resume = resume;
    loop {
        if progress.interrupted() {
            return Err(crate::tr!("Копирование отменено.").into());
        }
        directory
            .verify(&target)
            .map_err(|error| error.to_string())?;
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                if !keep {
                    match progress.resolve_conflict(CopyConflict {
                        destination,
                        can_replace: false,
                        remember: true,
                    }) {
                        CopyChoice::KeepBoth => keep = true,
                        CopyChoice::Skip => return Ok(false),
                        CopyChoice::Cancel => {
                            return Err(crate::tr!("Копирование отменено.").into());
                        }
                        CopyChoice::Replace => {
                            return Err(
                                crate::tr!("Замена при сетевом копировании недоступна.").into()
                            );
                        }
                    }
                }
                destination =
                    files::copy_name(&name, &target, number).map_err(|error| error.to_string())?;
                number += 1;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        if staged.is_none() {
            let opened = source.read(cancellable);
            let input = match opened {
                Ok(input) => input,
                Err(error) => {
                    if !progress.cancelled.load(Ordering::Relaxed) {
                        *progress.partial_download.lock().unwrap() = resume.take();
                    }
                    return Err(error.to_string());
                }
            };
            let streamed = input
                .query_info(INFO, cancellable)
                .ok()
                .and_then(|info| Stamp::get(&info));
            let can_resume =
                input.can_seek() && stamp.is_some() && streamed.as_ref() == stamp.as_ref();
            let (mut stage, mut bytes) = if let Some(partial) = resume.take() {
                if !can_resume
                    || stamp.as_ref() != Some(&partial.stamp)
                    || partial.bytes > partial.stamp.size
                {
                    return Err(crate::tr!(
                        "Сервер больше не подтверждает версию файла. Начните копирование заново."
                    )
                    .into());
                }
                partial.verify()?;
                progress
                    .record_stage(recovery::Stage::Local(partial.stage.path().to_owned()))
                    .map_err(|error| error.to_string())?;
                (partial.stage, partial.bytes)
            } else {
                let name = format!(".ar4y-download-{}", glib::uuid_string_random());
                progress
                    .record_stage(recovery::Stage::Local(target.join(&name)))
                    .map_err(|error| error.to_string())?;
                (
                    tempfile::Builder::new()
                        .prefix(&name)
                        .rand_bytes(0)
                        .tempfile_in(&target)
                        .map_err(|error| error.to_string())?,
                    0,
                )
            };
            if bytes != 0 {
                same_prefix(&input, stage.as_file_mut(), bytes, &progress.cancellable)?;
            }
            progress.file.lock().unwrap().replace(FileProgress {
                name: files::display(name.as_os_str()),
                copied: bytes,
                total,
            });
            match pump(
                |buffer| {
                    input
                        .read(buffer, cancellable)
                        .map_err(|error| error.to_string())
                },
                stage.as_file_mut(),
                &mut bytes,
                Some(total),
                progress,
            ) {
                Ok(()) => {}
                Err(PumpError::Input(error))
                    if bytes != 0 && can_resume && !progress.cancelled.load(Ordering::Relaxed) =>
                {
                    let identity = FileIdentity::from_metadata(
                        &stage
                            .as_file()
                            .metadata()
                            .map_err(|error| error.to_string())?,
                    );
                    *progress.partial_download.lock().unwrap() = Some(Partial {
                        stage,
                        identity,
                        stamp: streamed.expect("resume requires a stamp"),
                        bytes,
                    });
                    return Err(crate::trf!(
                        "{error}\nСохранено для докачки: {}.",
                        crate::panel::size_text(bytes),
                        error = error
                    ));
                }
                Err(PumpError::Input(error)) => return Err(error),
                Err(PumpError::Output(error)) => return Err(error.to_string()),
                Err(PumpError::Interrupted) => {
                    return Err(crate::tr!("Копирование отменено.").into());
                }
                Err(PumpError::Length) => {
                    return Err(
                        crate::tr!("Сетевой файл изменился или получен не полностью.").into(),
                    );
                }
            }
            input
                .close(cancellable)
                .map_err(|error| error.to_string())?;
            stage
                .as_file()
                .sync_all()
                .map_err(|error| error.to_string())?;
            let identity = FileIdentity::from_metadata(
                &stage
                    .as_file()
                    .metadata()
                    .map_err(|error| error.to_string())?,
            );
            staged = Some((stage, identity));
        }
        if progress.interrupted() {
            return Err(crate::tr!("Копирование отменено.").into());
        }
        // A late destination conflict can leave this staged file waiting for
        // user input. Recheck the selected source on every publication attempt.
        verify_source(source, info, &progress.cancellable)?;
        directory
            .verify(&target)
            .map_err(|error| error.to_string())?;
        let (stage, identity) = staged.as_ref().unwrap();
        identity
            .verify(stage.path())
            .map_err(|error| error.to_string())?;
        match files::publish_copy(stage.path(), &destination, files::publish) {
            Ok(()) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, gio::File, Vec<u8>) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("remote");
        let data = [b'a'; 80 * 1024]
            .into_iter()
            .chain([b'b'; 99])
            .collect::<Vec<_>>();
        fs::write(&path, &data).unwrap();
        (root, gio::File::for_path(path), data)
    }

    #[test]
    fn retry_reads_from_the_verified_offset_after_a_read_failure() -> Result<(), String> {
        let (root, remote, data) = fixture();
        let progress = JobProgress::default();
        let input = remote.read(Some(&progress.cancellable)).unwrap();
        let mut stage = tempfile::NamedTempFile::new_in(root.path()).unwrap();
        let mut total = 0;
        let mut read_once = false;
        let error = pump(
            |buffer| {
                if std::mem::replace(&mut read_once, true) {
                    return Err("fixture connection lost".into());
                }
                input
                    .read(&mut buffer[..70 * 1024], Some(&progress.cancellable))
                    .map_err(|err| err.to_string())
            },
            stage.as_file_mut(),
            &mut total,
            Some(data.len() as u64),
            &progress,
        );
        assert!(matches!(error, Err(PumpError::Input(_))));
        assert_eq!(total, 70 * 1024);
        let info = remote
            .query_info(INFO, NO_LINKS, Some(&progress.cancellable))
            .unwrap();
        let stamp = Stamp::get(&info).ok_or("local fixture must expose an ETag")?;
        let identity = FileIdentity::from_metadata(&stage.as_file().metadata().unwrap());
        let partial = Partial {
            stage,
            identity,
            stamp,
            bytes: total,
        };
        let destination = root.path().join("dest");
        fs::create_dir(&destination).unwrap();
        let directory = DirectoryIdentity::from_path(&destination).unwrap();
        assert!(copy(
            &remote,
            &destination,
            directory,
            &info,
            Some(partial),
            &progress
        )?);
        assert_eq!(fs::read(destination.join("remote")).unwrap(), data);
        assert_eq!(fs::read_dir(destination).unwrap().count(), 1);
        Ok(())
    }

    #[test]
    fn refuses_to_append_to_a_different_prefix() {
        let (root, remote, _) = fixture();
        let cancel = gio::Cancellable::new();
        let input = remote.read(Some(&cancel)).unwrap();
        let mut stage = tempfile::NamedTempFile::new_in(root.path()).unwrap();
        stage.write_all(b"changed").unwrap();
        assert!(same_prefix(&input, stage.as_file_mut(), 7, &cancel).is_err());
        assert_eq!(fs::read(stage.path()).unwrap(), b"changed");
    }

    #[test]
    fn refuses_to_accept_a_short_download() {
        let progress = JobProgress::default();
        let mut data = &b"short"[..];
        let mut output = Vec::new();
        let mut copied = 0;
        assert!(matches!(
            pump(
                |buffer| data.read(buffer).map_err(|e| e.to_string()),
                &mut output,
                &mut copied,
                Some(10),
                &progress,
            ),
            Err(PumpError::Length)
        ));
        assert_eq!(copied, 5);
    }

    #[test]
    fn detects_same_size_changes_without_an_etag() {
        let (_root, remote, bytes) = fixture();
        let cancel = gio::Cancellable::new();
        let info = remote.query_info(INFO, NO_LINKS, Some(&cancel)).unwrap();
        info.remove_attribute("etag::value");
        let file = fs::OpenOptions::new()
            .write(true)
            .open(remote.path().unwrap())
            .unwrap();
        use std::os::unix::fs::FileExt;
        file.write_all_at(b"CHANGED", 0).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
            .unwrap();
        assert_eq!(file.metadata().unwrap().len(), bytes.len() as u64);
        assert!(verify_source(&remote, &info, &cancel).is_err());
    }
}
