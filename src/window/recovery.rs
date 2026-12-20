use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::Component,
};

use super::*;

const VERSION: u32 = 1;
const PREFIX: &str = "operation-";
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_RECORDS: usize = 64;
const MAX_STAGES: usize = 32;
const RECENT_COMPLETED: usize = 6;

#[derive(Clone)]
pub(super) struct Store {
    dir: PathBuf,
    identity: files::DirectoryIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    Local(PathBuf),
    Remote(RemoteUri),
    UnavailableRemote,
}

// Use OS bytes for local filenames. No stored record is ever executed.
type DiskStage = (bool, Vec<u8>);
type DiskNote = (
    u32,
    String,
    usize,
    usize,
    usize,
    Vec<String>,
    Option<String>,
    Option<DiskStage>,
    Vec<DiskStage>,
);

impl Stage {
    pub fn new(file: &gio::File) -> Self {
        if let Some(path) = file.path() {
            Self::Local(path)
        } else {
            RemoteUri::parse(&file.uri()).map_or(Self::UnavailableRemote, Self::Remote)
        }
    }

    fn record(&self) -> DiskStage {
        match self {
            Self::Local(path) => (false, path.as_os_str().as_bytes().to_vec()),
            Self::Remote(uri) => (true, uri.as_str().as_bytes().to_vec()),
            Self::UnavailableRemote => (true, Vec::new()),
        }
    }

    fn from_record((remote, bytes): DiskStage) -> io::Result<Self> {
        if remote {
            if bytes.is_empty() {
                return Ok(Self::UnavailableRemote);
            }
            return std::str::from_utf8(&bytes)
                .ok()
                .and_then(RemoteUri::parse)
                .map(Self::Remote)
                .filter(|stage| stage.parent().is_some())
                .ok_or_else(invalid_note);
        }
        if bytes.contains(&0) {
            return Err(invalid_note());
        }
        let path = PathBuf::from(OsString::from_vec(bytes));
        if !path.is_absolute()
            || path.components().any(|part| part == Component::ParentDir)
            || path.file_name().is_none()
        {
            return Err(invalid_note());
        }
        Ok(Self::Local(path))
    }

    pub fn label(&self) -> String {
        match self {
            Self::Local(path) => path_label(path),
            Self::Remote(uri) => Location::Remote(uri.clone()).label(),
            Self::UnavailableRemote => {
                crate::tr!("Сетевой временный каталог (адрес недоступен)").into()
            }
        }
    }

    pub fn parent(&self) -> Option<Location> {
        match self {
            Self::Local(path) => path.parent().map(|p| Location::Local(p.to_owned())),
            Self::Remote(uri) => {
                let location = Location::Remote(uri.clone());
                location
                    .is_transfer_remote()
                    .then(|| location.parent())
                    .flatten()
            }
            Self::UnavailableRemote => None,
        }
    }

    fn may_remain(&self, remote_failed: bool) -> bool {
        match self {
            Self::Local(path) => !matches!(
                fs::symlink_metadata(path),
                Err(e) if e.kind() == io::ErrorKind::NotFound
            ),
            Self::Remote(_) | Self::UnavailableRemote => remote_failed,
        }
    }
}

pub(super) struct Note {
    pub id: String,
    pub operation: String,
    pub total: usize,
    pub checked: usize,
    pub completed: usize,
    pub recent: Vec<String>,
    pub current: Option<String>,
    pending: Option<Stage>,
    leftovers: Vec<Stage>,
}

impl Note {
    pub fn stages(&self) -> impl Iterator<Item = &Stage> {
        self.pending.iter().chain(&self.leftovers)
    }

    fn record(&self) -> DiskNote {
        (
            VERSION,
            self.operation.clone(),
            self.total,
            self.checked,
            self.completed,
            self.recent.clone(),
            self.current.clone(),
            self.pending.as_ref().map(Stage::record),
            self.leftovers.iter().map(Stage::record).collect(),
        )
    }

    fn read(id: String, file: File) -> io::Result<Self> {
        let mut data = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut data)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(invalid_note());
        }
        let (version, operation, total, checked, completed, recent, current, pending, leftovers):
            DiskNote = serde_json::from_slice(&data)?;
        if version != VERSION
            || total == 0
            || checked > total
            || completed > checked
            || leftovers.len() > MAX_STAGES
            || recent.len() > RECENT_COMPLETED
            || recent.len() > completed
            || pending.is_some() && current.is_none()
            || current.is_some() && checked == total
        {
            return Err(invalid_note());
        }
        Ok(Self {
            id,
            operation,
            total,
            checked,
            completed,
            recent,
            current,
            pending: pending.map(Stage::from_record).transpose()?,
            leftovers: leftovers
                .into_iter()
                .map(Stage::from_record)
                .collect::<io::Result<_>>()?,
        })
    }
}

pub(super) struct Live {
    store: Store,
    note: Mutex<Note>,
}

impl Live {
    pub fn before_item(&self, label: String) -> io::Result<()> {
        let mut note = self.note.lock().unwrap();
        if note.leftovers.len() >= MAX_STAGES {
            return Err(io::Error::other(crate::tr!(
                "Слишком много временных объектов. Проверьте журнал операций."
            )));
        }
        if note.checked == 0 && self.store.ids()?.len() >= MAX_RECORDS {
            return Err(io::Error::other(crate::tr!(
                "Сначала проверьте сохранённые записи в журнале операций."
            )));
        }
        note.current = Some(label);
        if let Err(error) = self.store.save(&note) {
            // The worker won't touch this item. Keep the preceding results in memory.
            note.current = None;
            return Err(error);
        }
        Ok(())
    }

    pub fn stage(&self, stage: Stage) -> io::Result<()> {
        let mut note = self.note.lock().unwrap();
        note.pending = Some(stage);
        self.store.save(&note)
    }

    pub fn after_item(&self, completed: bool, remote_cleanup_failed: bool) {
        let mut note = self.note.lock().unwrap();
        note.checked += 1;
        let item = note.current.take();
        if completed {
            note.completed += 1;
            if let Some(item) = item {
                if note.recent.len() == RECENT_COMPLETED {
                    note.recent.remove(0);
                }
                note.recent.push(item);
            }
        }
        if let Some(stage) = note.pending.take() {
            if stage.may_remain(remote_cleanup_failed) {
                note.leftovers.push(stage);
            }
        }
        // Make the next checkpoint carry this result and the next item in one
        // write. In a crash the last action is deliberately marked uncertain.
    }

    pub fn checked(&self) -> usize {
        self.note.lock().unwrap().checked
    }

    pub fn finish(&self) -> io::Result<()> {
        let note = self.note.lock().unwrap();
        if note.current.is_some() {
            // Never discard a checkpoint for an item whose outcome is unknown.
            return Ok(());
        }
        if note.leftovers.is_empty() {
            match self.store.dismiss(&note.id) {
                Err(error) if note.checked == 0 && error.kind() == io::ErrorKind::NotFound => {
                    Ok(())
                }
                result => result,
            }
        } else {
            self.store.save(&note)
        }
    }
}

impl Store {
    pub fn new(dir: PathBuf, identity: files::DirectoryIdentity) -> Self {
        Self { dir, identity }
    }

    pub fn start(&self, operation: String, total: usize) -> Live {
        self.start_with_id(glib::uuid_string_random().into(), operation, total)
    }

    pub fn start_with_id(&self, id: String, operation: String, total: usize) -> Live {
        Live {
            store: self.clone(),
            note: Mutex::new(Note {
                id,
                operation,
                total,
                checked: 0,
                completed: 0,
                recent: Vec::new(),
                current: None,
                pending: None,
                leftovers: Vec::new(),
            }),
        }
    }

    fn ids(&self) -> io::Result<Vec<String>> {
        self.identity.verify(&self.dir)?;
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(PREFIX)?.strip_suffix(".json"))
                .filter(|id| valid_id(id))
            {
                ids.push(id.to_owned());
                if ids.len() > MAX_RECORDS {
                    return Err(io::Error::other(crate::tr!(
                        "Слишком много записей журнала операций."
                    )));
                }
            }
        }
        Ok(ids)
    }

    // A damaged entry should not hide all the other notes.
    pub fn load(&self, active: Option<&str>) -> io::Result<(Vec<Note>, usize)> {
        let mut invalid = 0;
        let mut notes = Vec::new();
        for id in self.ids()? {
            // Scanning can discard obsolete records. Never touch the active
            // checkpoint until the queue no longer references it.
            if active == Some(id.as_str()) {
                continue;
            }
            match self.load_one(&id) {
                Ok(Some(mut note)) => {
                    let had_leftovers = !note.leftovers.is_empty();
                    // A saved partial download can be published by a later job.
                    // Remove only local leftovers proven absent. Never dismiss an
                    // uncertain result merely because its temporary path is gone.
                    note.leftovers.retain(|stage| stage.may_remain(true));
                    if note.current.is_none() && had_leftovers && note.leftovers.is_empty() {
                        if self.dismiss(&id).is_err() {
                            invalid += 1;
                        }
                    } else {
                        notes.push(note);
                    }
                }
                Ok(None) => {}
                Err(_) => invalid += 1,
            }
        }
        Ok((notes, invalid))
    }

    pub fn load_one(&self, id: &str) -> io::Result<Option<Note>> {
        match crate::file_commands::regular(&self.path(id)?) {
            Ok(file) => Note::read(id.to_owned(), file).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn path(&self, id: &str) -> io::Result<PathBuf> {
        if !valid_id(id) {
            return Err(invalid_note());
        }
        self.identity.verify(&self.dir)?;
        Ok(self.dir.join(format!("{PREFIX}{id}.json")))
    }

    fn save(&self, note: &Note) -> io::Result<()> {
        let data = serde_json::to_vec(&note.record())?;
        if data.len() as u64 > MAX_BYTES {
            return Err(invalid_note());
        }
        self.identity.verify(&self.dir)?;
        let temp = tempfile::NamedTempFile::new_in(&self.dir)?;
        use std::io::Write;
        temp.as_file().write_all(&data)?;
        temp.as_file().sync_all()?;
        temp.persist(self.path(&note.id)?)
            .map_err(|error| error.error)?;
        self.sync_dir()
    }

    fn sync_dir(&self) -> io::Result<()> {
        self.identity.verify(&self.dir)?;
        File::open(&self.dir)?.sync_all()
    }

    pub fn dismiss(&self, id: &str) -> io::Result<()> {
        // Only the private journal entry is removed. Never touch the listed objects.
        fs::remove_file(self.path(id)?)?;
        self.sync_dir()
    }
}

fn invalid_note() -> io::Error {
    io::Error::other(crate::tr!("Недопустимая запись в журнале операций."))
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

pub(super) fn read_notes(store: &Store, active: Option<&str>) -> (Vec<Note>, Option<String>) {
    match store.load(active) {
        Ok((notes, invalid)) => (
            notes,
            (invalid != 0).then(|| {
                crate::trf!(
                    "Не удалось прочитать записей восстановления: {invalid}.",
                    invalid = invalid
                )
            }),
        ),
        Err(error) => (
            Vec::new(),
            Some(crate::trf!(
                "Не удалось прочитать журнал: {error}",
                error = error
            )),
        ),
    }
}

impl Commander {
    pub(super) async fn refresh_recovery(&self) {
        let Some(store) = &self.queue_store else {
            return;
        };
        let (recovery, active) = (store.recovery(), store.active_id());
        if let Ok((notes, warning)) =
            gio::spawn_blocking(move || read_notes(&recovery, active.as_deref())).await
        {
            self.recovery_notes.replace(notes);
            self.recovery_warning.replace(warning);
        } else {
            self.recovery_warning
                .replace(Some(crate::tr!("Сбой фонового чтения журнала.").into()));
        }
    }

    pub(super) fn has_recovery(&self) -> bool {
        !self.recovery_notes.borrow().is_empty() || self.recovery_warning.borrow().is_some()
    }

    pub(super) fn append_recovery(self: &Rc<Self>, rows: &gtk::Box, dialog: &gtk::Dialog) {
        if !self.has_recovery() {
            return;
        }
        let heading = recovery_label(crate::tr!("Требуют проверки"));
        heading.add_css_class("heading");
        rows.append(&heading);
        rows.append(&recovery_label(crate::tr!(
            "Операции не будут повторены. Проверьте исходник и назначение. \
             Отметка о проверке убирает только запись, не файлы. \
             Если для загрузки доступно «Докачать», не удаляйте её временный файл."
        )));
        if let Some(warning) = self.recovery_warning.borrow().as_ref() {
            rows.append(&recovery_label(warning));
        }
        for note in self.recovery_notes.borrow().iter() {
            let mut text = crate::trf!(
                "{}\nПодтверждено: {}. Проверено: {} из {}.",
                note.operation,
                note.completed,
                note.checked,
                note.total
            );
            if !note.recent.is_empty() {
                text.push_str(crate::tr!("\nПоследние завершённые:\n"));
                text.push_str(&note.recent.join("\n"));
            }
            if let Some(current) = &note.current {
                text.push_str(&crate::trf!(
                    "\nРезультат не подтверждён:\n{current}",
                    current = current
                ));
            }
            rows.append(&recovery_label(&text));
            for stage in note.stages() {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let label = recovery_label(&crate::trf!("Возможный остаток: {}", stage.label()));
                label.set_hexpand(true);
                label.set_width_chars(25);
                row.append(&label);
                if let Some(folder) = stage.parent() {
                    let open = gtk::Button::with_label(crate::tr!("Открыть папку"));
                    open.set_valign(gtk::Align::Center);
                    open.set_sensitive(self.can_navigate());
                    let state = Rc::downgrade(self);
                    let dialog = dialog.downgrade();
                    open.connect_clicked(move |_| {
                        if let Some(state) = state.upgrade().filter(|state| state.can_navigate()) {
                            if let Some(dialog) = dialog.upgrade() {
                                dialog.close();
                            }
                            state.navigate(state.active.get(), folder.clone());
                            state.set_status(crate::tr!(
                                "Временные объекты могут быть скрыты. Сверьте имя с журналом."
                            ));
                        }
                    });
                    row.append(&open);
                }
                rows.append(&row);
            }
            let reviewed = gtk::Button::with_label(crate::tr!("Пометить проверенным"));
            reviewed.set_halign(gtk::Align::Start);
            let state = Rc::downgrade(self);
            let dialog = dialog.downgrade();
            let id = note.id.clone();
            reviewed.connect_clicked(move |button| {
                let Some(state) = state.upgrade() else { return };
                button.set_sensitive(false);
                let (task, dialog, id, button) = (
                    state.clone(),
                    dialog.clone(),
                    id.clone(),
                    button.downgrade(),
                );
                state.queue_task(async move {
                    let Some(store) = &task.queue_store else {
                        return;
                    };
                    if store.owns_note(&id) {
                        if let Some(button) = button.upgrade() {
                            button.set_sensitive(true);
                        }
                        return;
                    }
                    let (recovery, record) = (store.recovery(), id.clone());
                    let removed = gio::spawn_blocking(move || recovery.dismiss(&record))
                        .await
                        .unwrap_or_else(|_| {
                            Err(io::Error::other(crate::tr!("Сбой фоновой записи журнала.")))
                        });
                    if let Some(dialog) = dialog.upgrade() {
                        dialog.close();
                    }
                    if let Err(error) = &removed {
                        task.show_error(
                            crate::tr!("Не удалось убрать запись"),
                            &error.to_string(),
                            true,
                        );
                    }
                    if !task.busy.get() {
                        task.refresh_recovery().await;
                    } else if removed.is_ok() {
                        task.recovery_notes
                            .borrow_mut()
                            .retain(|note| note.id != id);
                    }
                    task.update_queue();
                });
            });
            rows.append(&reviewed);
            rows.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
    }
}

fn recovery_label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .selectable(true)
        .xalign(0.0)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(root: &Path) -> io::Result<Store> {
        Ok(Store::new(
            root.to_owned(),
            files::DirectoryIdentity::from_path(root)?,
        ))
    }

    #[test]
    fn interrupted_operation_lists_the_uncertain_item_without_touching_data() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let staged = root.path().join(".ar4y-copy-fixture");
        let target = root.path().join("target");
        fs::write(&staged, b"incomplete")?;
        fs::write(&target, b"original destination")?;
        {
            let live = store(root.path())?.start("Замена".into(), 2);
            live.before_item("first".into())?;
            live.after_item(true, false);
            live.before_item("second".into())?;
            live.stage(Stage::Local(staged.clone()))?;
        }
        let store = store(root.path())?;
        let (notes, invalid) = store.load(None)?;
        assert_eq!(invalid, 0);
        let [note] = notes.as_slice() else {
            panic!("missing checkpoint")
        };
        assert_eq!((note.checked, note.completed, note.total), (1, 1, 2));
        assert_eq!(note.recent, ["first"]);
        assert_eq!(note.current.as_deref(), Some("second"));
        assert_eq!(note.stages().next(), Some(&Stage::Local(staged.clone())));
        assert!(store.dismiss("../target").is_err());
        store.dismiss(&note.id)?;
        assert!(store.load(None)?.0.is_empty());
        assert_eq!(fs::read(staged)?, b"incomplete");
        assert_eq!(fs::read(target)?, b"original destination");
        Ok(())
    }

    #[test]
    fn records_failed_remote_cleanup_but_clears_clean_successes() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let store = store(root.path())?;
        let live = store.start("Копирование".into(), 1);
        live.before_item("file".into())?;
        live.stage(Stage::Local(root.path().join(".ar4y-copy-gone")))?;
        live.after_item(true, false);
        live.finish()?;
        assert!(store.load(None)?.0.is_empty());

        let live = store.start("Копирование".into(), 2);
        let uri = RemoteUri::parse("sftp://server/share/.ar4y-copy-example").unwrap();
        live.before_item("file".into())?;
        live.stage(Stage::Remote(uri.clone()))?;
        live.after_item(false, true);
        live.before_item("another file".into())?;
        live.after_item(true, false);
        live.finish()?;
        let (notes, _) = store.load(None)?;
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].current, None);
        assert_eq!(notes[0].stages().next(), Some(&Stage::Remote(uri)));
        Ok(())
    }

    #[test]
    fn a_scan_cannot_discard_a_note_owned_by_the_active_queue() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let store = store(root.path())?;
        let live = store.start("Копирование".into(), 1);
        let stage = root.path().join(".ar4y-copy-leftover");
        live.before_item("file".into())?;
        live.stage(Stage::Local(stage.clone()))?;
        fs::create_dir(&stage)?;
        live.after_item(false, false);
        live.finish()?;
        let id = store.ids()?.pop().unwrap();
        fs::remove_dir(&stage)?;
        assert!(store.load(Some(&id))?.0.is_empty());
        assert!(store.load_one(&id)?.is_some());
        assert!(store.load(None)?.0.is_empty());
        assert!(store.load_one(&id)?.is_none());
        Ok(())
    }

    #[test]
    fn a_finished_resume_removes_the_stale_leftover_but_not_an_uncertain_result() -> io::Result<()>
    {
        let root = tempfile::tempdir()?;
        let store = store(root.path())?;
        let partial = root.path().join(".ar4y-download-original");
        fs::write(&partial, b"download")?;

        let failed = store.start("Загрузка".into(), 1);
        failed.before_item("file".into())?;
        failed.stage(Stage::Local(partial.clone()))?;
        failed.after_item(false, false);
        failed.finish()?;

        let uncertain = store.start("Другая операция".into(), 1);
        uncertain.before_item("uncertain".into())?;
        uncertain.stage(Stage::Local(root.path().join(".ar4y-copy-missing")))?;
        assert_eq!(store.load(None)?.0.len(), 2);

        let published = root.path().join("result");
        fs::rename(partial, &published)?;
        let (notes, invalid) = store.load(None)?;
        assert_eq!(invalid, 0);
        assert_eq!(store.ids()?.len(), 1);
        assert_eq!(notes[0].current.as_deref(), Some("uncertain"));
        assert_eq!(fs::read(published)?, b"download");
        Ok(())
    }

    #[test]
    fn reaching_the_stage_limit_does_not_lose_the_latest_leftover() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let store = store(root.path())?;
        let live = store.start("Копирование".into(), MAX_STAGES + 1);
        for index in 0..MAX_STAGES {
            let stage = root.path().join(format!(".ar4y-copy-fixture-{index}"));
            live.before_item(index.to_string())?;
            live.stage(Stage::Local(stage.clone()))?;
            fs::create_dir(&stage)?;
            live.after_item(false, false);
        }
        assert!(live.before_item("not started".into()).is_err());
        live.finish()?;
        let (notes, invalid) = store.load(None)?;
        assert_eq!(invalid, 0);
        assert_eq!(notes[0].checked, MAX_STAGES);
        assert!(notes[0].current.is_none());
        assert_eq!(notes[0].stages().count(), MAX_STAGES);
        Ok(())
    }

    #[test]
    fn the_worker_removes_its_checkpoint_on_successful_publication() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let journal = root.path().join("journal");
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&journal)?;
        fs::create_dir(&target)?;
        fs::write(&source, b"complete data")?;
        let store = store(&journal)?;
        let progress = JobProgress {
            recovery: Some(store.start("Копирование".into(), 1)),
            ..JobProgress::default()
        };
        let identity = files::FileIdentity::from_path(&source)?;
        let report = run_all(
            Job::Copy {
                directory: files::DirectoryIdentity::from_path(&target)?,
                target: target.clone(),
                intent: files::CopyIntent::Ordinary,
            },
            vec![(Location::Local(source), Some(identity))],
            &progress,
        );
        assert!(report.journal_error.is_none(), "{:?}", report.journal_error);
        assert!(report.failures.is_empty());
        assert_eq!(report.done, 1);
        assert_eq!(fs::read(target.join("source"))?, b"complete data");
        assert!(store.load(None)?.0.is_empty());
        Ok(())
    }
}
