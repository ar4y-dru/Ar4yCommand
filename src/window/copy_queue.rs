use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    future::Future,
    io::{self, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    },
    pin::Pin,
};

use rustix::fs::{FlockOperation, OFlags, flock};

use super::*;
use crate::files::{CopyIntent, DirectoryIdentity, FileIdentity};

pub(super) const MAX_PENDING: usize = 128;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ITEMS: usize = 10_000;
const VERSION: u32 = 2;
const FILE: &str = "copy-queue.json";

// Use OS bytes so queued files with non-UTF-8 names still work after restart.
type IdentityRecord = (u64, u64, i64, i64);
type FileRecord = (Vec<u8>, IdentityRecord);
// Keep the legacy booleans for ordinary and compared copies; "shelf" is a
// non-replacing copy and must not become ordinary when restored or retried.
type CopyRecord = (
    Vec<u8>,
    (u64, u64),
    serde_json::Value,
    Option<IdentityRecord>,
    Vec<FileRecord>,
);
// The active batch and waiting jobs change in one atomic replacement. The
// journal with this ID tells which prefix of the active batch must not replay.
type ActiveCopy = (String, CopyRecord);
type DiskQueue = (u32, Vec<CopyRecord>, Option<ActiveCopy>);
pub(super) type Waiting = VecDeque<Arc<QueuedCopy>>;
type DecodedQueue = (Waiting, Option<ActiveCopy>);

// FIFO transactions hold the logical queue from taking its snapshot through
// applying the worker's reply. The GTK thread never locks the disk store.
#[derive(Default)]
pub(super) struct Transactions {
    pending: RefCell<VecDeque<Pin<Box<dyn Future<Output = ()>>>>>,
    running: Cell<bool>,
}

impl Transactions {
    pub fn is_running(&self) -> bool {
        self.running.get()
    }
}

pub(super) struct Disk {
    store: Arc<Mutex<Store>>,
    recovery: recovery::Store,
    active_id: RefCell<Option<String>>,
}

impl Disk {
    pub fn new(store: Store) -> Self {
        Self {
            recovery: store.recovery(),
            active_id: RefCell::new(store.active_id()),
            store: Arc::new(Mutex::new(store)),
        }
    }

    pub fn recovery(&self) -> recovery::Store {
        self.recovery.clone()
    }

    pub fn has_active(&self) -> bool {
        self.active_id.borrow().is_some()
    }

    pub fn active_id(&self) -> Option<String> {
        self.active_id.borrow().clone()
    }

    pub fn owns_note(&self, id: &str) -> bool {
        self.active_id.borrow().as_deref() == Some(id)
    }

    pub async fn update<T: Send + 'static>(
        &self,
        perform: impl FnOnce(&Store) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let store = self.store.clone();
        let (result, active_id) = gio::spawn_blocking(move || {
            let store = store.lock().map_err(|_| queue_worker_error())?;
            let result = perform(&store);
            Ok::<_, io::Error>((result, store.active_id()))
        })
        .await
        .map_err(|_| queue_worker_error())??;
        self.active_id.replace(active_id);
        result
    }
}

fn queue_worker_error() -> io::Error {
    io::Error::other(crate::tr!(
        "Сбой фонового сохранения очереди. Перезапустите приложение."
    ))
}

pub(super) struct Store {
    dir: PathBuf,
    identity: DirectoryIdentity,
    active: RefCell<Option<ActiveCopy>>,
    // If a live worker exited, its exact progress wins over an older or
    // incompletely committed checkpoint. Keep it until the queue is synced.
    settled_prefix: Cell<Option<usize>>,
    _lock: File,
}

impl Store {
    pub fn open() -> io::Result<(Self, Waiting)> {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| glib::home_dir().join(".local/state"));
        Self::open_at(state.join("ar4ycommander"))
    }

    fn open_at(dir: PathBuf) -> io::Result<(Self, Waiting)> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let identity = DirectoryIdentity::from_path(&dir)?;
        if fs::symlink_metadata(&dir)?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(crate::tr!(
                "Каталог очереди должен быть доступен только владельцу."
            )));
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(dir.join("copy-queue.lock"))?;
        if !lock.metadata()?.is_file() {
            return Err(io::Error::other(crate::tr!(
                "Некорректный файл блокировки очереди."
            )));
        }
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        identity.verify(&dir)?;
        let (queue, active) = match crate::file_commands::regular(&dir.join(FILE)) {
            Ok(file) => Self::decode(file)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => (VecDeque::new(), None),
            Err(error) => return Err(error),
        };
        let store = Self {
            dir,
            identity,
            active: RefCell::new(active),
            settled_prefix: Cell::new(None),
            _lock: lock,
        };
        Ok((store, queue))
    }

    fn decode(file: File) -> io::Result<DecodedQueue> {
        let mut data = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut data)?;
        if data.len() as u64 > MAX_FILE_BYTES {
            return Err(io::Error::other(crate::tr!("Файл очереди слишком велик.")));
        }
        let invalid = || io::Error::other(crate::tr!("Неизвестный формат очереди копирования."));
        let (records, active) = match serde_json::from_slice::<DiskQueue>(&data) {
            Ok((VERSION, records, active)) => (records, active),
            _ => match serde_json::from_slice::<(u32, Vec<CopyRecord>)>(&data) {
                Ok((1, records)) => (records, None),
                _ => return Err(invalid()),
            },
        };
        if records.len() + usize::from(active.is_some()) > MAX_PENDING
            || active
                .as_ref()
                .is_some_and(|(id, _)| !recovery::valid_id(id))
        {
            return Err(invalid());
        }
        let queue = records
            .into_iter()
            .map(|record| decode_record(record).map(Arc::new))
            .collect::<io::Result<_>>()?;
        Ok((queue, active))
    }

    pub fn recovery(&self) -> recovery::Store {
        recovery::Store::new(self.dir.clone(), self.identity)
    }

    pub fn save(&self, queue: &Waiting) -> io::Result<()> {
        // Once rename succeeds the new waiting list is visible. Don't roll it
        // back in memory if the filesystem cannot sync the directory.
        let _ = self.write(queue, self.active.borrow().as_ref())?.sync_all();
        Ok(())
    }

    pub fn has_active(&self) -> bool {
        self.active.borrow().is_some()
    }

    pub fn active_id(&self) -> Option<String> {
        self.active.borrow().as_ref().map(|(id, _)| id.clone())
    }

    pub fn begin(&self, copy: &QueuedCopy, waiting: &Waiting) -> io::Result<Option<String>> {
        if self.has_active() {
            return Err(io::Error::other(crate::tr!(
                "Сначала восстановите прерванное задание."
            )));
        }
        let Some(record) = record(copy) else {
            return Ok(None);
        };
        let id: String = glib::uuid_string_random().into();
        let active = (id.clone(), record);
        // The worker syncs this same directory before touching the first item.
        let _ = self.write(waiting, Some(&active))?.sync_all();
        self.active.replace(Some(active));
        Ok(Some(id))
    }

    pub fn settle_prefix(&self, handled: usize) {
        self.settled_prefix.set(Some(handled));
    }

    // Clear the active entry before allowing the worker's journal to be dropped.
    pub fn clear_active(&self, waiting: &Waiting) -> io::Result<()> {
        self.write(waiting, None)?.sync_all()?;
        self.active.take();
        self.settled_prefix.take();
        Ok(())
    }

    pub fn restore_active(&self, waiting: &mut Waiting) -> io::Result<()> {
        let mut copy = {
            let active = self.active.borrow();
            let Some((id, record)) = active.as_ref() else {
                return Ok(());
            };
            let mut copy = decode_record(record.clone())?;
            let started = if let Some(handled) = self.settled_prefix.get() {
                handled
            } else if let Some(note) = self.recovery().load_one(id)? {
                if note.total != copy.items.len() {
                    return Err(checkpoint_mismatch());
                }
                // The live worker persisted 'current' before any side effect.
                // Its outcome might be unknown, so never replay that item.
                note.checked + usize::from(note.current.is_some())
            } else {
                0
            };
            if started > copy.items.len() {
                return Err(checkpoint_mismatch());
            }
            copy.items.drain(..started);
            copy
        };
        let restored = !copy.items.is_empty();
        if restored {
            copy.label = copy_label(
                &copy.items,
                &copy.job.copy_destination().expect("local copy"),
            );
            waiting.push_front(Arc::new(copy));
        }
        if let Err(error) = self.clear_active(waiting) {
            if restored {
                waiting.pop_front();
            }
            return Err(error);
        }
        Ok(())
    }

    fn write(&self, queue: &Waiting, active: Option<&ActiveCopy>) -> io::Result<File> {
        self.identity.verify(&self.dir)?;
        let temp = tempfile::NamedTempFile::new_in(&self.dir)?;
        let limited = BoundedWriter {
            file: temp.as_file(),
            bytes: 0,
        };
        let records = queue
            .iter()
            .filter_map(|copy| record(copy))
            .collect::<Vec<_>>();
        serde_json::to_writer(limited, &(VERSION, records, active))?;
        temp.as_file().sync_all()?;
        let directory = File::open(&self.dir)?;
        self.identity.verify(&self.dir)?;
        temp.persist(self.dir.join(FILE))
            .map_err(|error| error.error)?;
        Ok(directory)
    }
}

fn checkpoint_mismatch() -> io::Error {
    io::Error::other(crate::tr!("Журнал не соответствует прерванному заданию."))
}

fn decode_record((target, directory, mode, expected, items): CopyRecord) -> io::Result<QueuedCopy> {
    let target = absolute_path(target)?;
    if items.is_empty() || items.len() > MAX_ITEMS {
        return Err(io::Error::other(crate::tr!(
            "Недопустимое количество объектов в задании."
        )));
    }
    let items: Vec<JobItem> = items
        .into_iter()
        .map(|(bytes, identity)| {
            Ok((
                Location::Local(absolute_path(bytes)?),
                Some(FileIdentity::from_record(identity)),
            ))
        })
        .collect::<io::Result<_>>()?;
    Ok(QueuedCopy {
        label: copy_label(&items, &path_label(&target)),
        job: Job::Copy {
            target,
            directory: DirectoryIdentity::from_record(directory),
            intent: match (mode, expected) {
                (serde_json::Value::Bool(false), None) => CopyIntent::Ordinary,
                (serde_json::Value::Bool(true), expected) => {
                    CopyIntent::Compared(expected.map(FileIdentity::from_record))
                }
                (serde_json::Value::String(mode), None) if mode == "shelf" => CopyIntent::Shelf,
                _ => {
                    return Err(io::Error::other(crate::tr!(
                        "Недопустимая запись в очереди."
                    )));
                }
            },
        },
        items,
    })
}

fn copy_label(items: &[JobItem], target: &str) -> String {
    if let [(source, _)] = items {
        format!("{} → {target}", source.label())
    } else {
        crate::trf!("Объектов: {} → {target}", items.len(), target = target)
    }
}

struct BoundedWriter<'a> {
    file: &'a File,
    bytes: u64,
}

impl Write for BoundedWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes + buf.len() as u64 > MAX_FILE_BYTES {
            return Err(io::Error::other(crate::tr!(
                "Очередь слишком велика для сохранения."
            )));
        }
        let n = self.file.write(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn valid_path(bytes: &[u8]) -> bool {
    bytes.starts_with(b"/") && bytes.len() <= 4095 && !bytes.contains(&0)
}

fn absolute_path(bytes: Vec<u8>) -> io::Result<PathBuf> {
    if !valid_path(&bytes) {
        return Err(io::Error::other(crate::tr!(
            "Файл очереди содержит недопустимый путь."
        )));
    }
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

fn job_has_record(copy: &QueuedCopy) -> bool {
    let Job::Copy { target, .. } = &copy.job else {
        return false;
    };
    valid_path(target.as_os_str().as_bytes())
        && !copy.items.is_empty()
        && copy.items.len() <= MAX_ITEMS
        && copy.items.iter().all(|(location, identity)| {
            identity.is_some()
                && location
                    .local_path()
                    .is_some_and(|path| valid_path(path.as_os_str().as_bytes()))
        })
}

fn record(copy: &QueuedCopy) -> Option<CopyRecord> {
    let Job::Copy {
        target,
        directory,
        intent,
    } = &copy.job
    else {
        return None;
    };
    job_has_record(copy).then(|| {
        let items = copy
            .items
            .iter()
            .map(|(source, identity)| {
                (
                    source.local_path().unwrap().as_os_str().as_bytes().to_vec(),
                    identity.unwrap().record(),
                )
            })
            .collect();
        let (mode, expected) = match intent {
            CopyIntent::Ordinary => (false.into(), None),
            CopyIntent::Shelf => ("shelf".into(), None),
            // Reconfirm replacements after a restart.
            CopyIntent::Sync(expected) => (true.into(), Some(expected.record())),
            CopyIntent::Compared(expected) => (true.into(), expected.map(FileIdentity::record)),
        };
        (
            target.as_os_str().as_bytes().to_vec(),
            directory.record(),
            mode,
            expected,
            items,
        )
    })
}

impl Commander {
    pub(super) fn queue_task(self: &Rc<Self>, task: impl Future<Output = ()> + 'static) {
        self.queue_transactions
            .pending
            .borrow_mut()
            .push_back(Box::pin(task));
        if self.queue_transactions.running.replace(true) {
            return;
        }
        self.update_buttons();
        let state = self.clone();
        glib::spawn_future_local(async move {
            loop {
                let next = state.queue_transactions.pending.borrow_mut().pop_front();
                let Some(task) = next else { break };
                task.await;
            }
            state.queue_transactions.running.set(false);
            state.update_buttons();
        });
    }

    pub(super) async fn persist_queue(&self, waiting: &Waiting) -> io::Result<()> {
        if let Some(store) = &self.queue_store {
            let waiting = waiting.clone();
            store.update(move |store| store.save(&waiting)).await?;
        }
        Ok(())
    }

    pub(super) async fn finish_copy_checkpoint(
        &self,
        progress: Arc<JobProgress>,
        count: usize,
        result: &mut std::thread::Result<Report>,
    ) {
        let store = self.queue_store.as_ref().expect("durable copy store");
        let mut waiting = self.copy_queue.borrow().clone();
        match result {
            Ok(report) if report.journal_error.is_none() => {
                let finished = store
                    .update(move |store| {
                        // The final report covers the entire batch, including a cancelled tail.
                        store.settle_prefix(count);
                        store.clear_active(&waiting)?;
                        progress
                            .recovery
                            .as_ref()
                            .expect("durable copy journal")
                            .finish()
                    })
                    .await;
                if let Err(error) = finished {
                    report.journal_error = Some(error.to_string());
                    if store.has_active() {
                        self.set_pause(true);
                    }
                }
            }
            incomplete => {
                let reported = incomplete.is_ok();
                let restored = store
                    .update(move |store| {
                        let journal = progress.recovery.as_ref().expect("durable copy journal");
                        if reported {
                            // No side effect occurred for the item whose checkpoint
                            // failed. Its note may already have been renamed into place.
                            store.settle_prefix(journal.checked());
                        }
                        store.restore_active(&mut waiting)?;
                        let cleanup = if reported { journal.finish() } else { Ok(()) };
                        Ok((waiting, cleanup))
                    })
                    .await;
                self.set_pause(true);
                let restored = match restored {
                    Ok((waiting, cleanup)) => {
                        self.copy_queue.replace(waiting);
                        cleanup
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = restored {
                    self.show_error(
                        crate::tr!("Не удалось восстановить очередь"),
                        &error.to_string(),
                        true,
                    );
                }
            }
        }
    }

    pub(super) fn transient_queued(&self) -> usize {
        let queue = self.copy_queue.borrow();
        if self.queue_store.is_none() {
            queue.len()
        } else {
            queue.iter().filter(|copy| !job_has_record(copy)).count()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_shelf_conflict_policy_after_restart() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let target = root.path().join("destination");
        fs::write(&source, "content")?;
        fs::create_dir(&target)?;
        let item = (
            Location::Local(source.clone()),
            Some(FileIdentity::from_path(&source)?),
        );
        let queue_path = root.path().join("queue");
        let (store, mut queue) = Store::open_at(queue_path.clone())?;
        queue.push_back(Arc::new(QueuedCopy {
            job: Job::Copy {
                directory: DirectoryIdentity::from_path(&target)?,
                target,
                intent: CopyIntent::Shelf,
            },
            items: vec![item.clone()],
            label: String::new(),
        }));
        store.save(&queue)?;
        drop(store);
        let (_store, mut queue) = Store::open_at(queue_path)?;
        let restored = queue.pop_front().unwrap();
        assert!(matches!(
            restored.job,
            Job::Copy {
                intent: CopyIntent::Shelf,
                ..
            }
        ));
        assert_eq!(restored.items, [item]);
        Ok(())
    }

    #[test]
    fn saves_pending_local_jobs_and_never_rebinds_a_changed_source() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = root
            .path()
            .join(OsString::from_vec(b"example\xff".to_vec()));
        let target = root.path().join("dest");
        fs::write(&source, "original")?;
        fs::create_dir(&target)?;
        let path = root.path().join("queue");
        let (store, mut queue) = Store::open_at(path.clone())?;
        assert!(Store::open_at(path.clone()).is_err());
        let directory = DirectoryIdentity::from_path(&target)?;
        let identity = FileIdentity::from_path(&source)?;
        queue.push_back(Arc::new(QueuedCopy {
            job: Job::Copy {
                target: target.clone(),
                directory,
                intent: CopyIntent::Compared(None),
            },
            items: vec![(Location::Local(source.clone()), Some(identity))],
            label: String::new(),
        }));
        store.save(&queue)?;
        drop(store);
        fs::write(&source, "replacement")?;
        let (store, mut queue) = Store::open_at(path.clone())?;
        let copy = Arc::unwrap_or_clone(queue.pop_front().unwrap());
        let id = store.begin(&copy, &queue)?.unwrap();
        let progress = JobProgress {
            recovery: Some(store.recovery().start_with_id(id, copy.label, 1)),
            defer_recovery_finish: true,
            ..JobProgress::default()
        };
        assert_eq!(copy.items[0], (Location::Local(source), Some(identity)));
        let result = run_all(copy.job, copy.items, &progress);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(fs::read_dir(&target)?.count(), 0);
        store.clear_active(&queue)?;
        progress.recovery.unwrap().finish()?;
        drop(store);
        assert!(Store::open_at(path)?.1.is_empty());
        Ok(())
    }

    #[test]
    fn restores_all_items_before_the_first_checkpoint_and_only_the_tail_afterward() -> io::Result<()>
    {
        let root = tempfile::tempdir()?;
        let path = root.path().join("queue");
        let target = root.path().join("dest");
        fs::create_dir(&target)?;
        let items = ["first", "current", "last"]
            .map(|name| -> io::Result<JobItem> {
                let file = root.path().join(name);
                fs::write(&file, name)?;
                let identity = FileIdentity::from_path(&file)?;
                Ok((Location::Local(file), Some(identity)))
            })
            .into_iter()
            .collect::<io::Result<Vec<_>>>()?;
        let (store, waiting) = Store::open_at(path.clone())?;
        let batch = QueuedCopy {
            job: Job::Copy {
                target: target.clone(),
                directory: DirectoryIdentity::from_path(&target)?,
                intent: CopyIntent::Ordinary,
            },
            items: items.clone(),
            label: "batch".into(),
        };
        assert!(store.begin(&batch, &waiting)?.is_some());
        drop(store);

        let (store, mut waiting) = Store::open_at(path.clone())?;
        store.restore_active(&mut waiting)?;
        let restored = waiting.pop_front().unwrap();
        assert_eq!(restored.items, items);
        let id = store.begin(&restored, &waiting)?.unwrap();
        let later = QueuedCopy {
            job: batch.job,
            items: vec![items[0].clone()],
            label: "an explicitly queued later job".into(),
        };
        waiting.push_back(Arc::new(later));
        store.save(&waiting)?;
        let journal = store
            .recovery()
            .start_with_id(id.clone(), "copy".into(), items.len());
        journal.before_item(items[0].0.label())?;
        journal.after_item(true, false);
        journal.before_item(items[1].0.label())?;
        drop(store);

        let (store, mut waiting) = Store::open_at(path.clone())?;
        store.restore_active(&mut waiting)?;
        assert_eq!(waiting.len(), 2);
        assert_eq!(waiting[0].items, items[2..]);
        assert_eq!(waiting[1].items, items[..1]);
        assert!(!store.has_active());
        assert_eq!(
            store.recovery().load_one(&id)?.unwrap().current,
            Some(items[1].0.label()),
        );
        assert_eq!(fs::read_dir(target)?.count(), 0);
        drop(store);
        let (_, waiting) = Store::open_at(path)?;
        assert_eq!(waiting[0].items, items[2..]);
        Ok(())
    }

    #[test]
    fn keeps_the_live_progress_if_saving_the_restored_tail_fails() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("dest");
        fs::create_dir(&target)?;
        let items = ["copied", "not-started"]
            .map(|name| -> io::Result<JobItem> {
                let file = root.path().join(name);
                fs::write(&file, name)?;
                let identity = FileIdentity::from_path(&file)?;
                Ok((Location::Local(file), Some(identity)))
            })
            .into_iter()
            .collect::<io::Result<Vec<_>>>()?;
        let (store, mut waiting) = Store::open_at(root.path().join("queue"))?;
        let batch = QueuedCopy {
            job: Job::Copy {
                directory: DirectoryIdentity::from_path(&target)?,
                target,
                intent: CopyIntent::Ordinary,
            },
            items: items.clone(),
            label: "batch".into(),
        };
        let id = store.begin(&batch, &waiting)?.unwrap();
        let journal = store
            .recovery()
            .start_with_id(id.clone(), "copy".into(), items.len());
        journal.before_item(items[0].0.label())?;
        journal.after_item(true, false);
        journal.before_item(items[1].0.label())?;
        // Simulate a checkpoint whose rename happened but whose sync failed.
        // The UI knows the worker didn't start item 2 even though the note names it.
        store.settle_prefix(journal.checked());
        let queue_file = store.dir.join(FILE);
        let saved = store.dir.join("saved");
        fs::rename(&queue_file, &saved)?;
        fs::create_dir(&queue_file)?;
        assert!(store.restore_active(&mut waiting).is_err());
        assert!(waiting.is_empty());
        assert_eq!(store.active_id().as_deref(), Some(id.as_str()));
        assert!(store.recovery().load_one(&id)?.is_some());
        fs::remove_dir(&queue_file)?;
        fs::rename(saved, queue_file)?;

        store.restore_active(&mut waiting)?;
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].items, items[1..]);
        assert!(!store.has_active());
        Ok(())
    }

    #[test]
    fn refuses_to_overwrite_invalid_queue_state() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let (store, _) = Store::open_at(root.path().join("queue"))?;
        let path = store.dir.clone();
        drop(store);
        fs::write(path.join(FILE), b"invalid")?;
        assert!(Store::open_at(path.clone()).is_err());
        assert_eq!(fs::read(path.join(FILE))?, b"invalid");
        Ok(())
    }

    #[test]
    fn pausing_a_worker_resumes_or_unblocks_on_cancel() {
        use std::{sync::mpsc, thread};

        for cancel in [false, true] {
            let progress = JobProgress::default();
            progress.set_paused(true);
            thread::scope(|scope| {
                let (send, receive) = mpsc::channel();
                let job = &progress;
                scope.spawn(move || send.send(job.interrupted()).unwrap());
                let before = receive.recv_timeout(Duration::from_millis(70));
                if cancel {
                    progress.cancel();
                } else {
                    progress.set_paused(false);
                }
                assert_eq!(before, Err(mpsc::RecvTimeoutError::Timeout));
                assert_eq!(receive.recv_timeout(Duration::from_secs(2)), Ok(cancel));
            });
        }
    }
}
