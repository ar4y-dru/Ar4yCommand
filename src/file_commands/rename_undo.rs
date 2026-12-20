use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
};

use rustix::fs::{self as rx, Mode, OFlags, RenameFlags};

use super::Selected;
use crate::files::{DirectoryIdentity, FileIdentity, display};

#[derive(Clone)]
struct Change {
    from: PathBuf,
    to: PathBuf,
    directory: DirectoryIdentity,
    expected: FileIdentity,
}

impl Change {
    fn new((from, expected): &Selected, to: PathBuf) -> io::Result<Self> {
        let parent = from
            .parent()
            .filter(|_| {
                from.is_absolute() && from.file_name().is_some() && to.file_name().is_some()
            })
            .filter(|parent| to.parent() == Some(*parent))
            .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(Self {
            directory: DirectoryIdentity::from_path(parent)?,
            from: from.clone(),
            to,
            expected: *expected,
        })
    }

    fn parent(&self) -> &Path {
        self.from.parent().expect("renamed entry has a parent")
    }

    fn source_name(&self) -> &OsStr {
        self.from.file_name().expect("source file name")
    }

    fn target_name(&self) -> &OsStr {
        self.to.file_name().expect("destination file name")
    }

    fn open_parent(&self) -> io::Result<OwnedFd> {
        let dir = rx::open(
            self.parent(),
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| self.directory_error(error.into()))?;
        self.directory
            .verify_fd(&dir)
            .map_err(|error| self.directory_error(error))?;
        Ok(dir)
    }

    fn directory_error(&self, error: io::Error) -> io::Error {
        io::Error::new(
            error.kind(),
            crate::trf!(
                "Не удалось проверить папку «{}»: {error}",
                display(self.parent().as_os_str()),
                error = error
            ),
        )
    }

    fn changed_error(&self) -> io::Error {
        io::Error::other(crate::trf!(
            "Объект «{}» изменился или больше недоступен.",
            display(self.from.as_os_str())
        ))
    }

    fn occupied_error(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            crate::trf!("Имя уже занято: {}", display(self.to.as_os_str())),
        )
    }

    fn check(&self) -> io::Result<()> {
        let dir = self.open_parent()?;
        self.check_source(&dir)?;
        // No following links: even a dangling link occupies the old name.
        match FileIdentity::at(&dir, self.target_name()) {
            Ok(_) => Err(self.occupied_error()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn check_source(&self, dir: &OwnedFd) -> io::Result<()> {
        match FileIdentity::at(dir, self.source_name()) {
            Ok(actual) if actual == self.expected => Ok(()),
            Ok(_) => Err(self.changed_error()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(self.changed_error()),
            Err(error) => Err(error),
        }
    }

    fn run(&self) -> io::Result<(OwnedFd, File)> {
        let dir = self.open_parent()?;
        // Pin the object itself, including a symlink, without opening its
        // contents. Never take the undo identity from the new path alone.
        let object = File::from(
            rx::openat(
                &dir,
                self.source_name(),
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| {
                if error == rustix::io::Errno::NOENT {
                    self.changed_error()
                } else {
                    error.into()
                }
            })?,
        );
        if FileIdentity::from_metadata(&object.metadata()?) != self.expected {
            return Err(self.changed_error());
        }
        self.directory
            .verify(self.parent())
            .map_err(|error| self.directory_error(error))?;
        self.check_source(&dir)?;
        rx::renameat_with(
            &dir,
            self.source_name(),
            &dir,
            self.target_name(),
            RenameFlags::NOREPLACE,
        )
        .map_err(|error| {
            if error == rustix::io::Errno::EXIST {
                self.occupied_error()
            } else {
                io::Error::new(
                    io::Error::from(error).kind(),
                    crate::trf!(
                        "Не удалось изменить имя «{}»: {error}",
                        display(self.from.as_os_str()),
                        error = error
                    ),
                )
            }
        })?;
        Ok((dir, object))
    }

    fn reverse(mut self, dir: &OwnedFd, object: &File) -> io::Result<Self> {
        let after = FileIdentity::from_metadata(&object.metadata()?);
        // A rename itself changes ctime. Check the name against the pinned
        // object before recording its post-rename identity for undo.
        if !FileIdentity::at(dir, self.target_name()).is_ok_and(|actual| actual == after) {
            return Err(io::Error::other(crate::trf!(
                "Не удалось подтвердить новое имя «{}». Отмена для этого объекта недоступна.",
                display(self.to.as_os_str())
            )));
        }
        std::mem::swap(&mut self.from, &mut self.to);
        self.expected = after;
        Ok(self)
    }
}

#[derive(Clone, Default)]
pub(crate) struct RenameUndo(Vec<Change>);

impl RenameUndo {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn paths(&self) -> impl Iterator<Item = (&Path, &Path)> {
        self.0
            .iter()
            .rev()
            .map(|step| (step.from.as_path(), step.to.as_path()))
    }

    pub(crate) fn revert(&mut self) -> io::Result<usize> {
        self.revert_with(|change| change.run().map(drop))
    }

    fn revert_with(
        &mut self,
        mut rename: impl FnMut(&Change) -> io::Result<()>,
    ) -> io::Result<usize> {
        // If a batch already has a conflict or a stale object, leave it all
        // alone. If an error races the checks, keep only the unfinished tail.
        for change in self.0.iter().rev() {
            change.check()?;
        }
        let total = self.len();
        while let Some(change) = self.0.last() {
            if let Err(error) = rename(change) {
                let done = total - self.len();
                return Err(io::Error::new(
                    error.kind(),
                    crate::trf!(
                        "Возвращено имён: {done} из {total}. {error}",
                        done = done,
                        total = total,
                        error = error
                    ),
                ));
            }
            self.0.pop();
        }
        Ok(total)
    }
}

#[derive(Default)]
pub(crate) struct RenameReport {
    pub(crate) changed: usize,
    pub(crate) undo: RenameUndo,
    pub(crate) error: Option<io::Error>,
}

pub(super) fn apply<'a>(
    pairs: impl IntoIterator<Item = (&'a Selected, PathBuf)>,
) -> io::Result<RenameReport> {
    let mut changes = Vec::new();
    for (selected, target) in pairs {
        if selected.0 != target {
            let change = Change::new(selected, target)?;
            change.check()?;
            changes.push(change);
        }
    }
    let mut report = RenameReport::default();
    for change in changes {
        match change.run() {
            Ok((dir, object)) => {
                report.changed += 1;
                match change.reverse(&dir, &object) {
                    Ok(reverse) => report.undo.0.push(reverse),
                    Err(error) => {
                        report.error = Some(error);
                        break;
                    }
                }
            }
            Err(error) => {
                report.error = Some(error);
                break;
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_commands::{RenameRule, apply_rename_plan, rename};
    use std::{
        fs,
        os::unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, symlink},
        },
    };

    fn selected(path: &Path) -> io::Result<Selected> {
        Ok((path.to_path_buf(), FileIdentity::from_path(path)?))
    }

    fn rule() -> RenameRule {
        RenameRule {
            mask: "new-[N][E]".into(),
            find: String::new(),
            replacement: String::new(),
            regex: false,
            start: 1,
            digits: 1,
        }
    }

    #[test]
    fn undoes_a_single_rename_without_following_links_or_losing_name_bytes() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let before = root.path().join(OsStr::from_bytes(b"old-\xff"));
        let after = root.path().join("new.txt");
        symlink("missing", &before)?;
        let inode = fs::symlink_metadata(&before)?.ino();
        let report = rename(&selected(&before)?, "new.txt")?;
        assert!(report.error.is_none());
        assert_eq!(report.changed, 1);
        assert_eq!(fs::read_link(&after)?, Path::new("missing"));
        let mut undo = report.undo;
        assert_eq!(undo.revert()?, 1);
        assert!(undo.is_empty());
        assert_eq!(fs::read_link(&before)?, Path::new("missing"));
        assert_eq!(fs::symlink_metadata(&before)?.ino(), inode);
        assert!(fs::symlink_metadata(&after).is_err());
        Ok(())
    }

    #[test]
    fn an_occupied_old_name_blocks_the_whole_batch_until_it_is_free() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let first = root.path().join("one.txt");
        let second = root.path().join("two.txt");
        let new_first = first.with_file_name("new-one.txt");
        let new_second = second.with_file_name("new-two.txt");
        fs::write(&first, b"one")?;
        fs::write(&second, b"two")?;
        let RenameReport {
            error, mut undo, ..
        } = apply_rename_plan(&[selected(&first)?, selected(&second)?], &rule())?;
        assert!(error.is_none());
        symlink("missing", &first)?;
        assert_eq!(
            undo.revert().unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(undo.len(), 2);
        assert_eq!(fs::read_link(&first)?, Path::new("missing"));
        assert!(!second.exists());
        assert_eq!(fs::read(&new_first)?, b"one");
        assert_eq!(fs::read(&new_second)?, b"two");
        fs::remove_file(&first)?;
        assert_eq!(undo.revert()?, 2);
        assert_eq!(fs::read(&first)?, b"one");
        assert_eq!(fs::read(&second)?, b"two");
        assert!(!new_first.exists() && !new_second.exists());
        Ok(())
    }

    #[test]
    fn undo_never_rebinds_to_a_replacement_with_the_new_name() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let new = source.with_file_name("new");
        let parked = source.with_file_name("parked");
        fs::write(&source, b"original")?;
        let mut undo = rename(&selected(&source)?, "new")?.undo;
        fs::rename(&new, &parked)?;
        fs::write(&new, b"other")?;
        assert!(undo.revert().is_err());
        assert_eq!(undo.len(), 1);
        assert!(!source.exists());
        assert_eq!(fs::read(&new)?, b"other");
        assert_eq!(fs::read(&parked)?, b"original");
        Ok(())
    }

    #[test]
    fn undo_checks_identity_even_if_the_inode_did_not_change() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let new = source.with_file_name("new");
        fs::write(&source, b"original")?;
        let mut undo = rename(&selected(&source)?, "new")?.undo;
        // On Linux the writes can share the coarse ctime clock tick, so
        // wait long enough for the rewrite to become a distinct revision.
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::write(&new, b"modified")?;
        assert!(undo.revert().is_err());
        assert!(!source.exists());
        assert_eq!(fs::read(&new)?, b"modified");
        Ok(())
    }

    #[test]
    fn undo_refuses_a_symlink_in_place_of_the_parent_directory() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let parent = root.path().join("folder");
        let moved = parent.with_file_name("moved");
        fs::create_dir(&parent)?;
        let source = parent.join("source");
        fs::write(&source, b"original")?;
        let mut undo = rename(&selected(&source)?, "new")?.undo;
        fs::rename(&parent, &moved)?;
        symlink(&moved, &parent)?;
        assert!(undo.revert().is_err());
        assert_eq!(fs::read(moved.join("new"))?, b"original");
        assert!(!moved.join("source").exists());
        Ok(())
    }

    #[test]
    fn remembers_only_successful_renames_when_a_batch_stops_partway() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let parent = root.path().join("folder");
        fs::create_dir(&parent)?;
        let child = parent.join("note.txt");
        fs::write(&child, b"original")?;
        // Renaming the parent makes the later child path unavailable.
        let mut report = apply_rename_plan(&[selected(&parent)?, selected(&child)?], &rule())?;
        assert_eq!(report.changed, 1);
        assert!(report.error.is_some());
        assert_eq!(report.undo.revert()?, 1);
        assert_eq!(fs::read(child)?, b"original");
        Ok(())
    }

    #[test]
    fn a_conflict_after_undo_preflight_keeps_only_the_unfinished_tail() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let first = root.path().join("one");
        let second = root.path().join("two");
        fs::write(&first, b"one")?;
        fs::write(&second, b"two")?;
        let mut undo = apply_rename_plan(&[selected(&first)?, selected(&second)?], &rule())?.undo;
        let error = undo
            .revert_with(|change| {
                if change.to == first {
                    fs::write(&first, b"late conflict")?;
                }
                change.run().map(drop)
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(undo.len(), 1);
        assert_eq!(fs::read(&first)?, b"late conflict");
        assert_eq!(fs::read(&second)?, b"two");
        assert_eq!(fs::read(first.with_file_name("new-one"))?, b"one");
        fs::remove_file(&first)?;
        assert_eq!(undo.revert()?, 1);
        assert_eq!(fs::read(&first)?, b"one");
        assert_eq!(fs::read(&second)?, b"two");
        Ok(())
    }
}
