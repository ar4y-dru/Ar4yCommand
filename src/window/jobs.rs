use std::{
    cell::RefCell,
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use gtk::{gio, prelude::*};

use crate::file_commands::UndoAction;

use super::{
    archive_panel, files,
    locations::{self, Location, RemoteUri},
    network_copy, network_download, path_label, recovery, remote_actions,
};

#[derive(Clone)]
pub(super) enum Job {
    Copy {
        target: PathBuf,
        directory: files::DirectoryIdentity,
        intent: files::CopyIntent,
    },
    NetworkCopy {
        target: Location,
        directory: Option<files::DirectoryIdentity>,
        snapshots: Arc<HashMap<RemoteUri, locations::RemoteIdentity>>,
        resume: Option<Arc<Mutex<Option<network_download::Partial>>>>,
    },
    ArchiveCopy {
        target: PathBuf,
        directory: files::DirectoryIdentity,
    },
    Move {
        target: PathBuf,
        directory: files::DirectoryIdentity,
    },
    Trash,
    Remote(remote_actions::Operation),
    Wfx(Arc<crate::wfx::Job>),
    NewFolder {
        parent: PathBuf,
        name: String,
    },
}

struct JobDone {
    done: bool,
    undo: Option<UndoAction>,
    undo_unavailable: bool,
}

impl JobDone {
    fn completed(done: bool) -> Self {
        Self {
            done,
            undo: None,
            undo_unavailable: false,
        }
    }

    fn with_undo(undo: UndoAction) -> Self {
        Self {
            done: true,
            undo: Some(undo),
            undo_unavailable: false,
        }
    }

    fn without_undo() -> Self {
        Self::completed(true)
    }

    fn undo_unavailable() -> Self {
        Self {
            done: true,
            undo: None,
            undo_unavailable: true,
        }
    }
}

impl Job {
    pub(super) fn copy_destination(&self) -> Option<String> {
        match self {
            Self::Copy { target, .. } | Self::ArchiveCopy { target, .. } => {
                Some(path_label(target))
            }
            Self::NetworkCopy { target, .. } => Some(target.label()),
            _ => None,
        }
    }

    fn run(
        &self,
        source: &Location,
        identity: Option<files::FileIdentity>,
        progress: &JobProgress,
    ) -> Result<JobDone, JobError> {
        if let Self::NetworkCopy {
            target,
            directory,
            snapshots,
            resume,
        } = self
        {
            let partial = resume.as_ref().and_then(|slot| slot.lock().unwrap().take());
            let snapshot = match source {
                Location::Remote(uri) => snapshots.get(uri),
                _ => None,
            };
            return network_copy::copy(
                source, identity, snapshot, target, *directory, partial, progress,
            )
            .map(JobDone::completed)
            .map_err(JobError::Other);
        }
        if let Self::ArchiveCopy { target, directory } = self {
            return archive_panel::copy(source, target, *directory, progress)
                .map(JobDone::completed)
                .map_err(|error| JobError::Other(error.to_string()));
        }
        if let Self::Wfx(operation) = self {
            return operation
                .run(source, identity)
                .map(|()| JobDone::without_undo())
                .map_err(JobError::Other);
        }
        if let Self::Remote(action) = self {
            return action
                .run(source, &progress.cancellable)
                .map(JobDone::completed)
                .map_err(JobError::Other);
        }
        let path = source.local_path().ok_or_else(|| {
            JobError::Other(crate::tr!("Операция доступна только для локальных файлов.").into())
        })?;
        if let Some(identity) = identity {
            identity
                .verify(path)
                .map_err(|error| JobError::Other(error.to_string()))?;
        }
        let mut update = |name: &std::ffi::OsStr, copied, total| {
            progress.update_local(name, copied, total);
        };
        let record_stage =
            |path: &Path| progress.record_stage(recovery::Stage::Local(path.to_owned()));
        let mut control = files::TransferControl {
            verify: progress.verify_copy,
            progress: &mut Some(&mut update),
            cancelled: &|| progress.interrupted(),
            record_stage: Some(&record_stage),
        };
        match self {
            Self::Copy {
                target,
                directory,
                intent,
            } => files::copy_with_conflicts_recorded(
                (path, identity.expect("copy requires a selected file")),
                (target, *directory),
                *intent,
                &mut control,
                &mut |conflict| progress.resolve_conflict(conflict),
            )
            .map(|outcome| match outcome {
                files::CopyOutcome::Skipped => JobDone::completed(false),
                files::CopyOutcome::Replaced => JobDone::undo_unavailable(),
                files::CopyOutcome::Created(Some(record)) => {
                    JobDone::with_undo(UndoAction::copy(record))
                }
                files::CopyOutcome::Created(None) => JobDone::undo_unavailable(),
            })
            .map_err(|error| JobError::Other(error.to_string())),
            Self::Move { target, directory } => {
                let identity = identity.expect("move requires a selected file");
                files::move_selected_recorded(path, identity, target, *directory, &mut control)
                    .map(|record| {
                        record.map_or_else(JobDone::undo_unavailable, |record| {
                            JobDone::with_undo(UndoAction::move_record(record))
                        })
                    })
                    .map_err(JobError::Move)
            }
            Self::Trash => files::trash(path)
                .map(|()| JobDone::without_undo())
                .map_err(|error| JobError::Other(error.to_string())),
            Self::NewFolder { parent, name } => files::make_dir_recorded(parent, name)
                .map(|record| JobDone::with_undo(UndoAction::directory(record)))
                .map_err(|error| JobError::Other(error.to_string())),
            Self::NetworkCopy { .. }
            | Self::ArchiveCopy { .. }
            | Self::Remote(_)
            | Self::Wfx(_) => unreachable!(),
        }
    }
}

enum JobError {
    Move(std::io::Error),
    Other(String),
}

impl JobError {
    fn report_on_cancel(&self) -> bool {
        // After publication a cancelled cross-volume move leaves both copies.
        matches!(self, Self::Move(error) if error.kind() != std::io::ErrorKind::Interrupted)
    }

    fn message(self) -> String {
        match self {
            Self::Move(error) => error.to_string(),
            Self::Other(message) => message,
        }
    }
}

pub(super) struct Report {
    pub(super) done: usize,
    pub(super) failures: Vec<Failure>,
    pub(super) skipped: usize,
    pub(super) cancelled: bool,
    pub(super) journal_error: Option<String>,
    pub(super) undo: Vec<UndoAction>,
    pub(super) undo_unavailable: usize,
}

pub(super) struct Failure {
    pub(super) item: JobItem,
    pub(super) message: String,
    pub(super) partial: Option<network_download::Partial>,
}

pub(super) type JobItem = (Location, Option<files::FileIdentity>);

pub(super) struct FileProgress {
    pub(super) name: String,
    pub(super) copied: u64,
    pub(super) total: u64,
}

#[derive(Clone)]
pub(super) struct QueuedCopy {
    pub(super) job: Job,
    pub(super) items: Vec<JobItem>,
    pub(super) label: String,
}

pub(super) struct JobHistory {
    pub(super) description: String,
    pub(super) retries: Vec<(String, RefCell<Option<QueuedCopy>>)>,
}

#[derive(Default)]
pub(super) struct JobProgress {
    pub(super) rate_limit: Arc<AtomicUsize>,
    pub(super) transferred: std::sync::atomic::AtomicU64,
    pub(super) pace: Mutex<Option<std::time::Instant>>,
    pub(super) verify_copy: bool,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) pause: Mutex<bool>,
    pub(super) pause_changed: Condvar,
    pub(super) cancellable: gio::Cancellable,
    pub(super) finished: AtomicUsize,
    pub(super) staged_files: AtomicUsize,
    pub(super) partial_download: Mutex<Option<network_download::Partial>>,
    pub(super) recovery: Option<recovery::Live>,
    pub(super) defer_recovery_finish: bool,
    pub(super) remote_cleanup_failed: AtomicBool,
    pub(super) file: Mutex<Option<FileProgress>>,
    pub(super) conflict: Mutex<
        Option<(
            files::CopyConflict,
            std::sync::mpsc::SyncSender<files::CopyChoice>,
        )>,
    >,
    pub(super) policy: Arc<Mutex<Option<files::CopyChoice>>>,
}

impl JobProgress {
    pub(super) fn record_stage(&self, stage: recovery::Stage) -> io::Result<()> {
        if let Some(recovery) = &self.recovery {
            recovery.stage(stage).map_err(|error| {
                io::Error::other(crate::trf!(
                    "Не удалось записать временный объект в журнал: {error}",
                    error = error
                ))
            })?;
        }
        Ok(())
    }

    pub(super) fn set_paused(&self, paused: bool) {
        *self.pause.lock().unwrap() = paused;
        self.pause_changed.notify_all();
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.set_paused(false);
        self.cancellable.cancel();
    }

    // Only call this at a checkpoint on a worker thread, never from GTK.
    pub(super) fn interrupted(&self) -> bool {
        let paused = self.pause.lock().unwrap();
        let _paused = self
            .pause_changed
            .wait_while(paused, |paused| {
                *paused && !self.cancelled.load(Ordering::Relaxed)
            })
            .unwrap();
        self.cancelled.load(Ordering::Relaxed)
    }

    pub(super) fn resolve_conflict(&self, conflict: files::CopyConflict) -> files::CopyChoice {
        use files::CopyChoice;
        if conflict.remember {
            if let Some(choice) = *self.policy.lock().unwrap() {
                if !matches!(choice, CopyChoice::Replace) || conflict.can_replace {
                    return choice;
                }
            }
        }
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        self.conflict.lock().unwrap().replace((conflict, sender));
        let choice = loop {
            if self.cancelled.load(Ordering::Relaxed) {
                break CopyChoice::Cancel;
            }
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(choice) => break choice,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break CopyChoice::Cancel,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        if matches!(choice, CopyChoice::Cancel) {
            self.cancel();
        }
        choice
    }
}

pub(super) fn run_all(job: Job, items: Vec<JobItem>, progress: &JobProgress) -> Report {
    let total = items.len();
    let mut result = Report {
        done: 0,
        failures: Vec::new(),
        skipped: 0,
        cancelled: false,
        journal_error: None,
        undo: Vec::new(),
        undo_unavailable: 0,
    };
    for (index, (path, identity)) in items.into_iter().enumerate() {
        if progress.interrupted() {
            result.skipped += total - index;
            result.cancelled = true;
            break;
        }
        if let Some(journal) = &progress.recovery {
            if let Err(error) = journal.before_item(path.label()) {
                result.skipped += total - index;
                result.journal_error = Some(error.to_string());
                break;
            }
        }
        *progress.file.lock().unwrap() = None;
        progress.staged_files.store(0, Ordering::Relaxed);
        progress
            .remote_cleanup_failed
            .store(false, Ordering::Relaxed);
        let outcome = job.run(&path, identity, progress);
        let partial = progress.partial_download.lock().unwrap().take();
        let cancelled = progress.cancelled.load(Ordering::Relaxed);
        let partial = if cancelled { None } else { partial };
        let cleanup_failed = progress.remote_cleanup_failed.load(Ordering::Relaxed);
        if let Some(journal) = &progress.recovery {
            journal.after_item(matches!(&outcome, Ok(done) if done.done), cleanup_failed);
        }
        match outcome {
            Ok(done) if done.done => {
                result.done += 1;
                result.undo.extend(done.undo);
                result.undo_unavailable += usize::from(done.undo_unavailable);
            }
            Ok(_) => result.skipped += 1,
            Err(error) => {
                let report_error = !cancelled || error.report_on_cancel() || cleanup_failed;
                if report_error {
                    let mut message = format!("{}: {}", path.label(), error.message());
                    if cleanup_failed {
                        message.push_str(crate::tr!(
                            "\nМог остаться временный каталог. Проверьте журнал операций."
                        ));
                    }
                    result.failures.push(Failure {
                        item: (path, identity),
                        message,
                        partial,
                    });
                }
                if cancelled {
                    result.skipped += total - index - usize::from(report_error);
                    result.cancelled = true;
                    break;
                }
            }
        }
        progress.finished.store(index + 1, Ordering::Relaxed);
    }
    if let Some(journal) = progress
        .recovery
        .as_ref()
        .filter(|_| !progress.defer_recovery_finish)
    {
        if let Err(error) = journal.finish() {
            let message = result.journal_error.get_or_insert_with(String::new);
            if !message.is_empty() {
                message.push('\n');
            }
            message.push_str(&error.to_string());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_commands::{HistoryEntry, OperationHistory};
    use std::fs;

    fn local(path: &Path) -> JobItem {
        (Location::Local(path.to_owned()), None)
    }

    #[test]
    fn new_folder_job_records_an_undoable_creation() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let name = "created by job";
        let report = run_all(
            Job::NewFolder {
                parent: root.path().to_owned(),
                name: name.into(),
            },
            vec![local(root.path())],
            &JobProgress::default(),
        );
        assert_eq!(report.done, 1);
        assert_eq!(report.undo.len(), 1);
        let mut history = OperationHistory::default();
        history.record(HistoryEntry::new("Создание папки", report.undo));
        assert_eq!(history.undo()?, 1);
        assert!(!root.path().join(name).exists());
        assert_eq!(history.redo()?, 1);
        assert!(root.path().join(name).is_dir());
        Ok(())
    }

    #[test]
    fn copy_job_records_only_new_destinations() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source_dir = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source_dir)?;
        fs::create_dir(&target)?;
        let source = source_dir.join("file.txt");
        fs::write(&source, b"new")?;
        let directory = files::DirectoryIdentity::from_path(&target)?;
        let job = Job::Copy {
            target: target.clone(),
            directory,
            intent: files::CopyIntent::Ordinary,
        };
        let report = run_all(
            job.clone(),
            vec![(
                Location::Local(source.clone()),
                Some(files::FileIdentity::from_path(&source)?),
            )],
            &JobProgress::default(),
        );
        assert_eq!(report.done, 1);
        assert_eq!(report.undo.len(), 1);
        let mut history = OperationHistory::default();
        history.record(HistoryEntry::new("Копирование", report.undo));
        assert_eq!(history.undo()?, 1);
        assert!(!target.join("file.txt").exists());
        assert_eq!(history.redo()?, 1);
        assert_eq!(fs::read(target.join("file.txt"))?, b"new");

        fs::write(target.join("file.txt"), b"old")?;
        let progress = JobProgress::default();
        *progress.policy.lock().unwrap() = Some(files::CopyChoice::Replace);
        let report = run_all(
            job,
            vec![(
                Location::Local(source.clone()),
                Some(files::FileIdentity::from_path(&source)?),
            )],
            &progress,
        );
        assert_eq!(report.done, 1);
        assert!(report.undo.is_empty());
        Ok(())
    }

    #[test]
    fn same_device_move_job_records_an_undoable_move() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source_dir = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source_dir)?;
        fs::create_dir(&target)?;
        let source = source_dir.join("file.txt");
        fs::write(&source, b"moved")?;
        let report = run_all(
            Job::Move {
                target: target.clone(),
                directory: files::DirectoryIdentity::from_path(&target)?,
            },
            vec![(
                Location::Local(source.clone()),
                Some(files::FileIdentity::from_path(&source)?),
            )],
            &JobProgress::default(),
        );
        assert_eq!(report.done, 1);
        assert_eq!(report.undo.len(), 1);
        let mut history = OperationHistory::default();
        history.record(HistoryEntry::new("Перемещение", report.undo));
        assert_eq!(history.undo()?, 1);
        assert_eq!(fs::read(&source)?, b"moved");
        assert!(!target.join("file.txt").exists());
        Ok(())
    }
}
