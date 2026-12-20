use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use gtk::{gdk, gio, glib, pango, prelude::*};

use crate::{
    files,
    locations::{self, Kind, Location, Place, RemoteUri},
    panel::Panel,
    workspace::Folder,
};

mod archive_panel;
mod batch_rename;
mod command_palette;
mod comments;
mod compare_dirs;
mod context_menu;
mod copy_queue;
mod diagnostics;
mod disk_usage;
mod file_menu;
mod file_shelf;
mod gallery;
mod inline_preview;
pub(crate) mod labels;
mod live_panels;
mod network_copy;
mod network_credentials;
mod network_download;
mod network_favorites;
mod operations;
mod plugins;
mod preferences;
mod rail;
mod recovery;
mod remote_actions;
mod rename_undo;
mod search_dialog;
mod shortcuts;
mod system_actions;
mod terminal;
mod workspaces;

use network_copy::accepts_network_copy;

const NAV_HINT: &str = "Tab — сменить панель    ·    Ctrl+L — ввести путь";

#[derive(Clone)]
enum Job {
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
    NewFolder {
        parent: PathBuf,
        name: String,
    },
}

impl Job {
    fn copy_destination(&self) -> Option<String> {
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
    ) -> Result<bool, JobError> {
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
            .map_err(JobError::Other);
        }
        if let Self::ArchiveCopy { target, directory } = self {
            return archive_panel::copy(source, target, *directory, progress)
                .map_err(|error| JobError::Other(error.to_string()));
        }
        if let Self::Remote(action) = self {
            return action
                .run(source, &progress.cancellable)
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
            } => files::copy_with_conflicts(
                (path, identity.expect("copy requires a selected file")),
                (target, *directory),
                *intent,
                &mut control,
                &mut |conflict| progress.resolve_conflict(conflict),
            )
            .map_err(|error| JobError::Other(error.to_string())),
            Self::Move { target, directory } => {
                let identity = identity.expect("move requires a selected file");
                files::move_selected(path, identity, target, *directory, &mut control)
                    .map(|()| true)
                    .map_err(JobError::Move)
            }
            Self::Trash => files::trash(path)
                .map(|()| true)
                .map_err(|error| JobError::Other(error.to_string())),
            Self::NewFolder { parent, name } => files::make_dir(parent, name)
                .map(|()| true)
                .map_err(|error| JobError::Other(error.to_string())),
            Self::NetworkCopy { .. } | Self::ArchiveCopy { .. } | Self::Remote(_) => unreachable!(),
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

struct Report {
    done: usize,
    failures: Vec<Failure>,
    skipped: usize,
    cancelled: bool,
    journal_error: Option<String>,
}

struct Failure {
    item: JobItem,
    message: String,
    partial: Option<network_download::Partial>,
}

type JobItem = (Location, Option<files::FileIdentity>);

struct FileProgress {
    name: String,
    copied: u64,
    total: u64,
}

#[derive(Clone)]
struct QueuedCopy {
    job: Job,
    items: Vec<JobItem>,
    label: String,
}

struct JobHistory {
    description: String,
    retries: Vec<(String, RefCell<Option<QueuedCopy>>)>,
}

#[derive(Default)]
struct JobProgress {
    rate_limit: Arc<AtomicUsize>,
    transferred: std::sync::atomic::AtomicU64,
    pace: Mutex<Option<std::time::Instant>>,
    verify_copy: bool,
    cancelled: AtomicBool,
    pause: Mutex<bool>,
    pause_changed: Condvar,
    cancellable: gio::Cancellable,
    finished: AtomicUsize,
    staged_files: AtomicUsize,
    partial_download: Mutex<Option<network_download::Partial>>,
    recovery: Option<recovery::Live>,
    defer_recovery_finish: bool,
    remote_cleanup_failed: AtomicBool,
    file: Mutex<Option<FileProgress>>,
    conflict: Mutex<
        Option<(
            files::CopyConflict,
            std::sync::mpsc::SyncSender<files::CopyChoice>,
        )>,
    >,
    policy: Arc<Mutex<Option<files::CopyChoice>>>,
}

impl JobProgress {
    fn record_stage(&self, stage: recovery::Stage) -> io::Result<()> {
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

    fn set_paused(&self, paused: bool) {
        *self.pause.lock().unwrap() = paused;
        self.pause_changed.notify_all();
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.set_paused(false);
        self.cancellable.cancel();
    }

    // Only call this at a checkpoint on a worker thread, never from GTK.
    fn interrupted(&self) -> bool {
        let paused = self.pause.lock().unwrap();
        let _paused = self
            .pause_changed
            .wait_while(paused, |paused| {
                *paused && !self.cancelled.load(Ordering::Relaxed)
            })
            .unwrap();
        self.cancelled.load(Ordering::Relaxed)
    }

    fn resolve_conflict(&self, conflict: files::CopyConflict) -> files::CopyChoice {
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

fn run_all(job: Job, items: Vec<JobItem>, progress: &JobProgress) -> Report {
    let total = items.len();
    let mut result = Report {
        done: 0,
        failures: Vec::new(),
        skipped: 0,
        cancelled: false,
        journal_error: None,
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
            journal.after_item(matches!(outcome, Ok(true)), cleanup_failed);
        }
        match outcome {
            Ok(true) => result.done += 1,
            Ok(false) => result.skipped += 1,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    View,
    Edit,
    Copy,
    Move,
    NewFolder,
    Trash,
}

enum LoadIntent {
    Independent,
    Refresh,
    Navigate(u64),
    Tab { select: usize, close_previous: bool },
    Linked(Folder),
}

struct Commander {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    panes: [Panel; 2],
    actions: [gtk::Button; 6],
    bindings: RefCell<[shortcuts::Binding; shortcuts::COMMANDS.len()]>,
    rail: rail::Rail,
    destinations: [Location; 6],
    status: gtk::Label,
    progress: gtk::ProgressBar,
    current_copy: gtk::Label,
    file_progress: gtk::ProgressBar,
    rate_limit: Arc<AtomicUsize>,
    transfer_menu: gtk::MenuButton,
    power_after: gtk::CheckButton,
    queue_button: gtk::MenuButton,
    queue_rows: gtk::Box,
    pause: gtk::Button,
    cancel: gtk::Button,
    active: Cell<usize>,
    preview: inline_preview::InlinePreview,
    hidden: gtk::ToggleButton,
    refresh: gtk::Button,
    busy: Cell<bool>,
    copying: Cell<bool>,
    paused: Cell<bool>,
    active_copy: RefCell<Option<Arc<JobProgress>>>,
    copy_queue: RefCell<copy_queue::Waiting>,
    queue_store: Option<copy_queue::Disk>,
    queue_transactions: copy_queue::Transactions,
    confirmed_close: Cell<bool>,
    copy_policy: Arc<Mutex<Option<files::CopyChoice>>>,
    job_history: RefCell<VecDeque<Rc<JobHistory>>>,
    recovery_notes: RefCell<Vec<recovery::Note>>,
    recovery_warning: RefCell<Option<String>>,
    preferences: preferences::Preferences,
    network_credentials: Rc<network_credentials::Manager>,
    workspaces: workspaces::Controls,
    system_actions: system_actions::SystemActions,
    clipboard_transfer: RefCell<Option<context_menu::Transfer>>,
    shelf: file_shelf::Shelf,
    terminal: terminal::Panel,
    last_rename: RefCell<Option<Arc<crate::file_commands::RenameUndo>>>,
    directory_watches: [RefCell<Option<live_panels::Watch>>; 2],
    reveal: [RefCell<Option<PathBuf>>; 2],
    home: PathBuf,
}

pub async fn build(app: &gtk::Application) {
    let loaded = gio::spawn_blocking(|| {
        let (store, mut queue) = copy_queue::Store::open()?;
        let restore_warning = store.restore_active(&mut queue).err().map(|error| {
            crate::trf!(
                "Не удалось восстановить очередь: {error}. Очередь остаётся на паузе.",
                error = error
            )
        });
        let (notes, warning) =
            recovery::read_notes(&store.recovery(), store.active_id().as_deref());
        let warning = restore_warning.or(warning);
        Ok::<_, io::Error>((store, queue, notes, warning))
    })
    .await
    .unwrap_or_else(|_| {
        Err(io::Error::other(crate::tr!(
            "Сбой фонового чтения очереди."
        )))
    });
    let (queue_store, queue, recovery_notes, queue_warning) = match loaded {
        Ok((store, queue, notes, warning)) => {
            (Some(copy_queue::Disk::new(store)), queue, notes, warning)
        }
        Err(error) => (
            None,
            VecDeque::new(),
            Vec::new(),
            Some(crate::trf!(
                "Не удалось открыть очередь и журнал восстановления: {error}. Задания доступны только в этом окне.",
                error = error
            )),
        ),
    };
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("ar4yCommander")
        .default_width(1120)
        .default_height(680)
        .build();
    window.set_size_request(680, 340);
    let header = gtk::HeaderBar::new();
    let brand = gtk::Label::new(Some("ar4yCommander"));
    brand.add_css_class("title");
    header.set_title_widget(Some(&brand));
    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_tooltip_text(Some(crate::tr!("Обновить обе панели (Ctrl+R)")));
    refresh.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Обновить обе панели"
    ))]);
    let hidden = gtk::ToggleButton::with_label(crate::tr!("Скрытые файлы"));
    hidden.set_tooltip_text(Some(crate::tr!(
        "Показать или скрыть файлы с точкой в начале имени (Ctrl+H)"
    )));
    header.pack_start(&refresh);
    header.pack_end(&hidden);
    window.set_titlebar(Some(&header));

    let panes = [
        Panel::new(crate::tr!("Левая панель")),
        Panel::new(crate::tr!("Правая панель")),
    ];
    let home = glib::home_dir();
    let destinations = Place::ALL.map(|place| place.location(&home));
    let rail = rail::Rail::new(window.upcast_ref());
    let right = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    right.append(&rail.root);
    panes[1].root.set_hexpand(true);
    right.append(&panes[1].root);
    let split = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .wide_handle(true)
        .vexpand(true)
        .start_child(&panes[0].root)
        .end_child(&right)
        .resize_start_child(true)
        .resize_end_child(true)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    // Give the two file views equal space, independently of their labels and the rail.
    let rail_ref = rail.root.downgrade();
    split.add_tick_callback(move |split, _| {
        let Some(rail) = rail_ref.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if split.width() <= 0 || (rail.is_visible() && rail.width() <= 0) {
            return glib::ControlFlow::Continue;
        }
        if !split.is_position_set() {
            let rail_width = if rail.is_visible() { rail.width() } else { 0 };
            split.set_position((split.width() - rail_width) / 2);
        }
        glib::ControlFlow::Break
    });
    let preview = inline_preview::InlinePreview::new(&split);
    content.append(&preview.layout);

    let strip = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    strip.set_homogeneous(true);
    strip.add_css_class("action-strip");
    let actions = [
        action_button("F3", crate::tr!("Просмотр")),
        action_button("F4", crate::tr!("Правка")),
        action_button("F5", crate::tr!("Копировать")),
        action_button("F6", crate::tr!("Переместить")),
        action_button("F7", crate::tr!("Новая папка")),
        action_button("F8", crate::tr!("В корзину")),
    ];
    for button in &actions {
        strip.append(button);
    }
    content.append(&strip);
    let status = gtk::Label::new(Some(crate::tr!(NAV_HINT)));
    status.set_xalign(0.0);
    status.set_ellipsize(pango::EllipsizeMode::End);
    status.add_css_class("app-status");
    status.set_hexpand(true);
    let progress = gtk::ProgressBar::new();
    progress.set_show_text(true);
    progress.set_hexpand(true);
    progress.set_visible(false);
    let cancel = gtk::Button::with_label(crate::tr!("Отменить"));
    cancel.set_visible(false);
    let current_copy = gtk::Label::new(None);
    current_copy.set_xalign(0.0);
    current_copy.set_ellipsize(pango::EllipsizeMode::Middle);
    current_copy.set_visible(false);
    let queue_button = gtk::MenuButton::builder().visible(false).build();
    let pause = gtk::Button::with_label(crate::tr!("Пауза"));
    pause.set_visible(false);
    let queue_rows = gtk::Box::new(gtk::Orientation::Vertical, 6);
    queue_rows.set_margin_top(8);
    queue_rows.set_margin_bottom(8);
    queue_rows.set_margin_start(10);
    queue_rows.set_margin_end(10);
    let queue_scroll = gtk::ScrolledWindow::builder()
        .min_content_width(300)
        .max_content_height(240)
        .propagate_natural_height(true)
        .child(&queue_rows)
        .build();
    let queue_popover = gtk::Popover::builder().child(&queue_scroll).build();
    queue_button.set_popover(Some(&queue_popover));
    let transfer_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    transfer_bar.append(&progress);
    let (transfer_menu, rate_limit, power_after) = operations::transfer_options();
    transfer_bar.append(&transfer_menu);
    transfer_bar.append(&queue_button);
    transfer_bar.append(&pause);
    transfer_bar.append(&cancel);
    let operation = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let file_progress = gtk::ProgressBar::builder()
        .show_text(true)
        .visible(false)
        .build();
    operation.set_margin_start(10);
    operation.set_margin_end(10);
    operation.append(&current_copy);
    operation.append(&file_progress);
    operation.append(&transfer_bar);
    content.append(&operation);
    let terminal = terminal::Panel::new();
    content.append(&terminal.root);
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.append(&status);
    content.append(&footer);
    let preferences = preferences::Preferences::new(&content, &split, &strip, &panes);
    let workspaces = workspaces::Controls::new(&preferences.settings);
    let bindings = RefCell::new(shortcuts::load(&preferences.settings));
    preferences.restore_layout(&window, &panes);
    window.set_child(Some(&content));

    let restored = queue.len();
    let queue_paused = restored != 0
        || queue_store
            .as_ref()
            .is_some_and(copy_queue::Disk::has_active);
    let state = Rc::new(Commander {
        window: window.downgrade(),
        panes,
        actions,
        bindings,
        rail,
        destinations,
        status,
        progress,
        current_copy,
        file_progress,
        transfer_menu,
        rate_limit,
        power_after,
        queue_button,
        queue_rows,
        pause,
        cancel,
        active: Cell::new(0),
        preview,
        hidden,
        refresh,
        busy: Cell::new(false),
        copying: Cell::new(false),
        paused: Cell::new(queue_paused),
        active_copy: RefCell::new(None),
        copy_queue: RefCell::new(queue),
        queue_store,
        queue_transactions: Default::default(),
        confirmed_close: Cell::new(false),
        copy_policy: Default::default(),
        job_history: RefCell::new(VecDeque::new()),
        recovery_notes: RefCell::new(recovery_notes),
        recovery_warning: RefCell::new(queue_warning.clone()),
        preferences,
        network_credentials: Rc::new(network_credentials::Manager::default()),
        workspaces,
        system_actions: Default::default(),
        clipboard_transfer: RefCell::new(None),
        shelf: Default::default(),
        terminal,
        last_rename: Default::default(),
        directory_watches: Default::default(),
        reveal: Default::default(),
        home,
    });
    workspaces::connect(&state, &window);
    let file_menu = file_menu::build(&state, &window);
    style_menu(&file_menu);
    header.pack_start(&file_menu);
    header.pack_start(&preferences::appearance_button(&state, &window));
    let preferences_menu = preferences::menu(&state, &window);
    style_menu(&preferences_menu);
    header.pack_start(&preferences_menu);
    header.pack_end(&system_actions::menu(&state, &window));
    state.connect(&window);
    state.update_queue();
    if let Some(warning) = queue_warning {
        state.set_status(&warning);
    } else if state.has_recovery() {
        state.set_status(crate::tr!("В журнале операций есть записи для проверки."));
    } else if restored != 0 {
        state.set_status(&crate::trf!(
            "Сохранённые задания: {restored}. Нажмите «Продолжить», чтобы запустить очередь.",
            restored = restored
        ));
    }
    shortcuts::refresh(&state);
    preferences::connect(&state);
    let initial = std::env::current_dir().unwrap_or_else(|_| state.home.clone());
    let [left, right] = state
        .preferences
        .start_directories([initial, state.home.clone()]);
    state.load(0, Location::Local(left));
    state.load(1, Location::Local(right));
    window.present();
    state.focus_pane(0);
    system_actions::check_updates(&state);
}

fn style_menu(button: &gtk::MenuButton) {
    if let Some(popover) = button.popover() {
        popover.set_has_arrow(false);
        popover.add_css_class("window-menu");
    }
}

fn action_button(key: &str, caption: &str) -> gtk::Button {
    let keycap = gtk::Label::new(Some(key));
    keycap.add_css_class("action-key");
    keycap.set_ellipsize(pango::EllipsizeMode::End);
    keycap.set_max_width_chars(12);
    let contents = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    contents.set_halign(gtk::Align::Center);
    contents.append(&keycap);
    let label = gtk::Label::new(Some(caption));
    label.set_ellipsize(pango::EllipsizeMode::End);
    contents.append(&label);
    let button = gtk::Button::builder().child(&contents).build();
    button.set_tooltip_text(Some(&format!("{caption} ({key})")));
    button.update_property(&[gtk::accessible::Property::Label(&format!(
        "{caption} ({key})"
    ))]);
    button
}

fn path_label(path: &Path) -> String {
    files::display(path.as_os_str())
}

async fn read_location(
    location: Location,
    hidden: bool,
    window: glib::WeakRef<gtk::ApplicationWindow>,
    linked: Option<Folder>,
    credentials: Rc<network_credentials::Manager>,
    settings: crate::settings::Settings,
) -> Result<locations::Listing, String> {
    match location {
        Location::Local(path) => gio::spawn_blocking(move || match linked {
            Some(Folder::Local(root)) => files::scan_within(&path, hidden, Some(&root)),
            _ => files::scan(&path, hidden),
        })
        .await
        .map_err(|_| crate::tr!("Сбой фонового чтения каталога.").to_owned())?
        .map_err(|error| error.to_string()),
        Location::Results(results) => gio::spawn_blocking(move || files::scan_results(results))
            .await
            .map_err(|_| crate::tr!("Не удалось открыть результаты поиска.").into()),
        Location::Archive(index, folder) => {
            gio::spawn_blocking(move || index.listing(folder, hidden))
                .await
                .map_err(|_| crate::tr!("Не удалось прочитать папку внутри архива.").to_owned())?
                .map_err(|error| error.to_string())
        }
        Location::Remote(uri) => {
            let first = locations::scan_remote(uri.clone(), hidden).await;
            let result = match first {
                Err(error)
                    if error.matches(gio::IOErrorEnum::NotMounted)
                        && !uri.is_network_root()
                        && linked.is_none() =>
                {
                    let window = window.upgrade().ok_or_else(|| {
                        crate::tr!("Окно сетевого подключения уже закрыто.").to_owned()
                    })?;
                    credentials.mount(&settings, &window, &uri).await?;
                    locations::scan_remote(uri, hidden).await
                }
                result => result,
            };
            result.map_err(|error| {
                if error.matches(gio::IOErrorEnum::NotSupported) {
                    crate::tr!("Сетевой протокол недоступен. Проверьте, что установлены модули GVfs.")
                        .into()
                } else if error.matches(gio::IOErrorEnum::NotMounted) {
                    crate::tr!("Сетевое подключение не смонтировано. Откройте его из диалога сетевых подключений.")
                        .into()
                } else {
                    error.to_string()
                }
            })
        }
    }
}

impl Commander {
    fn connect(self: &Rc<Self>, window: &gtk::ApplicationWindow) {
        inline_preview::connect(self);
        rail::connect(self);
        // The window owns this handler and thereby keeps the controller alive. All other handlers use weak refs.
        let state = self.clone();
        window.connect_close_request(move |window| {
            if state.busy.get() {
                state.set_status(crate::tr!("Дождитесь завершения файловой операции."));
                glib::Propagation::Stop
            } else if state.queue_transactions.is_running() {
                state.set_status(crate::tr!("Дождитесь сохранения очереди."));
                glib::Propagation::Stop
            } else if state.system_actions.keep_window_open() {
                state.set_status(crate::tr!(
                    "Дождитесь завершения обновления, системной команды или таймера."
                ));
                glib::Propagation::Stop
            } else {
                let transient = state.transient_queued();
                if transient != 0 && !state.confirmed_close.get() {
                    let weak_window = window.downgrade();
                    let weak = Rc::downgrade(&state);
                    state.confirm(
                        crate::tr!("Закрыть окно с незавершённой очередью?"),
                        &crate::trf!(
                            "Заданий, которые не сохранятся до следующего запуска: {transient}.",
                            transient = transient
                        ),
                        crate::tr!("Закрыть"),
                        true,
                        false,
                        move || {
                            if let (Some(state), Some(window)) =
                                (weak.upgrade(), weak_window.upgrade())
                            {
                                state.confirmed_close.set(true);
                                window.close();
                            }
                        },
                    );
                    return glib::Propagation::Stop;
                }
                state.preferences.save_session(&state, window);
                glib::Propagation::Proceed
            }
        });
        let weak = Rc::downgrade(self);
        self.pause.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                state.set_pause(!state.paused.get());
                if state.paused.get() {
                    state.set_status(crate::tr!(
                        "Копирование на паузе. Нажмите «Продолжить», чтобы возобновить."
                    ));
                } else {
                    if state.copying.get() {
                        state.set_status(crate::tr!("Продолжаю копирование…"));
                    }
                    state.schedule_next_copy();
                }
            }
        });
        for (i, pane) in self.panes.iter().enumerate() {
            context_menu::drop_target(self, i);
            let focus = gtk::EventControllerFocus::new();
            let weak = Rc::downgrade(self);
            focus.connect_enter(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.set_active(i);
                }
            });
            pane.root.add_controller(focus);
            let click = gtk::GestureClick::new();
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            click.connect_pressed(move |_, _, _, _| {
                if let Some(state) = weak.upgrade() {
                    state.set_active(i);
                }
            });
            pane.root.add_controller(click);

            let weak = Rc::downgrade(self);
            pane.address.connect_activate(move |entry| {
                if let Some(state) = weak.upgrade() {
                    state.enter_path(i, &entry.text());
                }
            });
            let focus = gtk::EventControllerFocus::new();
            let weak = Rc::downgrade(self);
            focus.connect_enter(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.ensure_address_completion(i);
                }
            });
            pane.address.add_controller(focus);
            let weak = Rc::downgrade(self);
            pane.address.connect_changed(move |entry| {
                if entry
                    .root()
                    .and_then(|root| root.focus())
                    .is_some_and(|focus| {
                        focus == *entry.upcast_ref::<gtk::Widget>() || focus.is_ancestor(entry)
                    })
                {
                    if let Some(state) = weak.upgrade() {
                        state.ensure_address_completion(i);
                    }
                }
            });
            let weak = Rc::downgrade(self);
            pane.up.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.go_up(i);
                }
            });

            let weak = Rc::downgrade(self);
            pane.selection.connect_selection_changed(move |_, _, _| {
                if let Some(state) = weak
                    .upgrade()
                    .filter(|state| !state.panes[i].applying_listing.get())
                {
                    state.panes[i].update_info();
                    state.update_buttons();
                }
            });
            let weak = Rc::downgrade(self);
            pane.selection.connect_items_changed(move |_, _, _, _| {
                if let Some(state) = weak
                    .upgrade()
                    .filter(|state| !state.panes[i].applying_listing.get())
                {
                    state.panes[i].update_info();
                    state.update_buttons();
                }
            });
            let weak = Rc::downgrade(self);
            pane.view.connect_activate(move |_, row| {
                if let Some(state) = weak.upgrade() {
                    state.open_row(i, row);
                }
            });
        }
        for (action, button) in [
            Action::View,
            Action::Edit,
            Action::Copy,
            Action::Move,
            Action::NewFolder,
            Action::Trash,
        ]
        .into_iter()
        .zip(&self.actions)
        {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.action(action);
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.hidden.connect_toggled(move |_| {
            if let Some(state) = weak.upgrade() {
                state.refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.refresh.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                state.refresh();
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            weak.upgrade().map_or(glib::Propagation::Proceed, |state| {
                state.key(key, modifiers)
            })
        });
        window.add_controller(keys);
    }

    fn key(self: &Rc<Self>, key: gdk::Key, modifiers: gdk::ModifierType) -> glib::Propagation {
        use gdk::{Key as K, ModifierType as M};
        let relevant = modifiers
            & (M::CONTROL_MASK | M::SHIFT_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK);
        let i = self.active.get();
        if key == K::Escape && relevant.is_empty() && workspaces::cancel_restore(self) {
            return glib::Propagation::Stop;
        }
        if (key.to_lower(), relevant) == command_palette::BINDING {
            command_palette::open(self);
            return glib::Propagation::Stop;
        }
        if shortcuts::activate(self, (key, relevant)) {
            return glib::Propagation::Stop;
        }
        if context_menu::key(self, key, relevant) {
            return glib::Propagation::Stop;
        }
        if preferences::key(self, key, relevant) {
            return glib::Propagation::Stop;
        }
        if let Some(command) = file_menu::shortcut(key, relevant) {
            if command == file_menu::Command::UndoRename && !self.panes[i].file_list_has_focus() {
                // Leave Ctrl+Z to the address and filter fields when typing.
                return glib::Propagation::Proceed;
            }
            file_menu::activate(self, command);
            return glib::Propagation::Stop;
        }
        match (key, relevant) {
            (K::F1 | K::F2, M::CONTROL_MASK) => self.panes[i].set_compact(key == K::F1),
            (K::Insert | K::KP_Insert, mask)
                if mask.is_empty() && self.panes[i].file_list_has_focus() =>
            {
                self.panes[i].toggle_cursor_selection();
            }
            (K::Up | K::Down, mask) if mask.is_empty() && self.panes[i].file_list_has_focus() => {
                if !self.panes[i].move_insert_cursor(key == K::Down) {
                    return glib::Propagation::Proceed;
                }
            }
            (K::Escape | K::Return | K::KP_Enter, mask)
                if mask.is_empty() && self.panes[i].file_list_has_focus() =>
            {
                let Some(row) = self.panes[i].insert_cursor() else {
                    return glib::Propagation::Proceed;
                };
                self.panes[i].end_insert_mode();
                if key != K::Escape {
                    self.open_row(i, row);
                }
            }
            (K::q | K::Q, M::CONTROL_MASK) => {
                if let Some(window) = self.window.upgrade() {
                    window.close();
                }
            }
            (K::f | K::F, M::CONTROL_MASK) => self.panes[i].focus_filter(),
            (K::Tab, mask) if mask.is_empty() => self.focus_pane(1 - i),
            (K::l | K::L, M::CONTROL_MASK) => {
                self.panes[i].address.grab_focus();
                self.panes[i].address.select_region(0, -1);
            }
            (K::r | K::R, M::CONTROL_MASK) => self.refresh(),
            (K::p | K::P, M::CONTROL_MASK) => self.toggle_inline_preview(),
            (K::h | K::H, M::CONTROL_MASK)
                if self.can_navigate() && self.panes.iter().all(|pane| !pane.loading.get()) =>
            {
                self.toggle_hidden()
            }
            (K::Up, M::ALT_MASK) => self.go_up(i),
            (K::_1, M::ALT_MASK) => self.open_place(0),
            (K::_2, M::ALT_MASK) => self.open_place(1),
            (K::_3, M::ALT_MASK) => self.open_place(2),
            (K::_4, M::ALT_MASK) => self.open_place(3),
            (K::_5, M::ALT_MASK) => self.open_place(4),
            (K::_6, M::ALT_MASK) => self.open_place(5),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    fn set_active(self: &Rc<Self>, i: usize) {
        if self.active.replace(i) != i {
            inline_preview::schedule(self, i);
        }
        for (index, panel) in self.panes.iter().enumerate() {
            panel.set_active(i == index);
        }
        self.update_buttons();
    }

    fn focus_pane(self: &Rc<Self>, i: usize) {
        self.set_active(i);
        self.panes[i].view.grab_focus();
    }

    fn set_status(&self, text: &str) {
        self.status.set_text(text);
        self.status.set_tooltip_text(Some(text));
    }

    fn toggle_inline_preview(&self) {
        let toggle = &self.preview.toggle;
        toggle.set_active(!toggle.is_active());
    }

    fn toggle_hidden(&self) {
        self.hidden.set_active(!self.hidden.is_active());
    }

    fn update_buttons(&self) {
        let i = self.active.get();
        let panel = &self.panes[i];
        let peer = &self.panes[1 - i];
        let idle = !self.file_operations_busy();
        let current = panel.location.borrow();
        let other = peer.location.borrow();
        let local = |loc: &Option<Location>| matches!(loc, Some(Location::Local(_)));
        let can_navigate = self.can_navigate();
        let ready = can_navigate
            && !panel.loading.get()
            && current.as_ref().is_some_and(Location::is_local_source);
        let has_selection = !panel.selected_rows().is_empty();
        let selected = ready && has_selection;
        let transfer = selected && !peer.loading.get() && local(&other) && *current != *other;
        let file = !panel.loading.get() && panel.document_target().is_some();
        let archive = !panel.loading.get() && matches!(*current, Some(Location::Archive(..)));
        let remote =
            !panel.loading.get() && current.as_ref().is_some_and(Location::is_transfer_remote);
        let remote_selection = remote && has_selection;
        for (button, enabled) in self.actions.iter().zip([
            file || archive && panel.document_entry().is_some(),
            idle && file,
            transfer
                || can_navigate && archive && !peer.loading.get() && local(&other) && has_selection
                || (can_navigate
                    && !panel.loading.get()
                    && !peer.loading.get()
                    && has_selection
                    && accepts_network_copy(current.as_ref(), other.as_ref())),
            idle && (transfer
                || remote_selection
                    && !peer.loading.get()
                    && remote_actions::can_move(current.as_ref(), other.as_ref())),
            idle && (!panel.loading.get() && local(&current) || remote),
            idle && (selected || remote_selection),
        ]) {
            button.set_sensitive(enabled);
        }
        for p in &self.panes {
            let has_parent = p
                .location
                .borrow()
                .as_ref()
                .and_then(Location::parent)
                .is_some();
            p.up.set_sensitive(can_navigate && !p.loading.get() && has_parent);
        }
        self.rail.update_buttons(self, current.as_ref());
        self.refresh
            .set_sensitive(can_navigate && self.panes.iter().all(|p| !p.loading.get()));
        self.hidden.set_sensitive(self.refresh.is_sensitive());
        workspaces::update_buttons(self);
        rename_undo::update_action(self);
    }

    fn can_navigate(&self) -> bool {
        (!self.busy.get() || self.copying.get()) && !self.workspaces.is_restoring()
    }

    fn file_operations_busy(&self) -> bool {
        // A confirmed copy must reserve its place even while its snapshot is
        // on the way to disk. Browsing and enqueuing other copies can continue.
        self.busy.get() || self.queue_transactions.is_running()
    }

    fn try_start_file_operation(&self) -> bool {
        if self.file_operations_busy() {
            self.set_status(crate::tr!(
                "Дождитесь завершения файловой операции или сохранения очереди."
            ));
            return false;
        }
        self.busy.set(true);
        true
    }

    fn set_loading(self: &Rc<Self>, i: usize, loading: bool) {
        self.panes[i].loading.set(loading);
        inline_preview::schedule(self, i);
    }

    fn open_place(self: &Rc<Self>, index: usize) {
        if !self.can_navigate() {
            return;
        }
        let i = self.active.get();
        self.set_status(crate::tr!(NAV_HINT));
        self.navigate(i, self.destinations[index].clone());
        self.focus_pane(i);
    }

    fn load(self: &Rc<Self>, i: usize, location: Location) {
        self.load_with(i, location, LoadIntent::Independent);
    }

    fn refresh_panel(self: &Rc<Self>, i: usize) {
        let pane = &self.panes[i];
        if pane.loading.get() || !self.can_navigate() {
            return;
        }
        let location = pane.location.borrow().clone();
        if let Some(location) = location {
            live_panels::cover_pending(self, i);
            self.load_with(i, location, LoadIntent::Refresh);
        } else {
            self.load(i, Location::Local(self.home.clone()));
        }
    }

    fn navigate(self: &Rc<Self>, i: usize, location: Location) {
        if !self.can_navigate() {
            return;
        }
        let serial = workspaces::navigation_started(self);
        self.load_with(i, location, LoadIntent::Navigate(serial));
    }

    fn invalidate_load(self: &Rc<Self>, i: usize) -> u64 {
        self.panes[i].advance_navigation();
        self.replace_listing_request(i)
    }

    fn replace_listing_request(&self, i: usize) -> u64 {
        let pane = &self.panes[i];
        if let Some(task) = pane.pending.borrow_mut().take() {
            task.abort();
        }
        let request = pane.request.get().wrapping_add(1);
        pane.request.set(request);
        request
    }

    fn load_with(self: &Rc<Self>, i: usize, location: Location, intent: LoadIntent) -> Option<u64> {
        if !self.can_navigate() {
            return None;
        }
        let pane = &self.panes[i];
        let refresh = matches!(intent, LoadIntent::Refresh);
        let request = if refresh {
            self.replace_listing_request(i)
        } else {
            self.invalidate_load(i)
        };
        self.set_loading(i, true);
        pane.update_info();
        self.update_buttons();
        let hidden = self.hidden.is_active();
        let label = location.label();
        let weak = Rc::downgrade(self);
        let window = self.window.clone();
        let credentials = self.network_credentials.clone();
        let settings = self.preferences.settings.clone();
        let task = glib::spawn_future_local(async move {
            let linked = match &intent {
                LoadIntent::Linked(root) => Some(root.clone()),
                _ => None,
            };
            let result =
                read_location(location, hidden, window, linked, credentials, settings).await;
            let Some(state) = weak.upgrade() else {
                return;
            };
            let pane = &state.panes[i];
            if pane.request.get() != request {
                return;
            }
            if matches!(intent, LoadIntent::Linked(_)) {
                workspaces::mirror_finished(&state, i, request);
            }
            state.set_loading(i, false);
            match result {
                Ok(listing) => {
                    if let LoadIntent::Tab {
                        select,
                        close_previous,
                    } = intent
                    {
                        preferences::select_loaded_tab(&state, i, select, close_previous);
                    }
                    state.install_listing(i, listing, refresh);
                }
                Err(error) => {
                    let prefix = match intent {
                        LoadIntent::Refresh => crate::tr!("не удалось обновить"),
                        LoadIntent::Linked(_) => crate::tr!("не удалось открыть парную папку"),
                        _ => crate::tr!("не удалось открыть"),
                    };
                    state.set_status(&format!("{}: {prefix} {label}: {error}", pane.name));
                    if !refresh {
                        state.reveal[i].borrow_mut().take();
                        if let Some(current) = pane.location.borrow().as_ref() {
                            pane.address.set_text(&current.label());
                        }
                    }
                    pane.update_info();
                    state.update_buttons();
                    return;
                }
            }
            pane.update_info();
            state.update_buttons();
            if let LoadIntent::Navigate(serial) = intent {
                workspaces::follow(&state, i, serial);
            }
        });
        *pane.pending.borrow_mut() = Some(task);
        Some(request)
    }

    fn install_listing(self: &Rc<Self>, i: usize, listing: locations::Listing, refresh: bool) {
        let pane = &self.panes[i];
        if listing.vanished != 0 {
            self.set_status(crate::tr!(
                "Во время чтения каталог изменился. Ctrl+R — обновить."
            ));
        }
        // Reading the contents of the same folder must not overwrite a draft
        // address, move the caret or change the tab/history. A real navigation
        // (including reopening the same path) still commits a new address.
        let navigation = !refresh || pane.location.borrow().as_ref() != Some(&listing.location);
        let label = navigation.then(|| listing.location.label());
        self.rail.remember_remote_listing(self, &listing);
        pane.set_listing(listing);
        // Retry a missing monitor after a successful read, even in the same folder.
        live_panels::watch(self, i);
        if let Some(label) = label {
            pane.address.set_text(&label);
            if let Some(path) = self.reveal[i].borrow_mut().take() {
                pane.select_path(&path);
            }
            preferences::location_changed(self, i);
        }
    }

    fn refresh(self: &Rc<Self>) {
        if self.panes.iter().any(|pane| pane.loading.get()) {
            return;
        }
        for i in 0..self.panes.len() {
            self.refresh_panel(i);
        }
    }

    fn ensure_address_completion(&self, i: usize) {
        use crate::settings::OptionId::{CompleteNames, CompletePaths};
        let settings = &self.preferences.settings;
        if settings.get(CompletePaths) {
            self.panes[i].ensure_completion(settings.get(CompleteNames));
        }
    }

    fn enter_path(self: &Rc<Self>, i: usize, entered: &str) {
        if entered.is_empty() || !self.can_navigate() {
            return;
        }
        let current = self.panes[i]
            .location
            .borrow()
            .clone()
            .unwrap_or_else(|| Location::Local(self.home.clone()));
        let dest = if entered == current.label() {
            current
        } else if let Some(uri) = RemoteUri::parse(entered) {
            Location::Remote(uri)
        } else if entered == "~" {
            Location::Local(self.home.clone())
        } else if let Some(rest) = entered.strip_prefix("~/") {
            Location::Local(self.home.join(rest.trim_start_matches('/')))
        } else if Path::new(entered).is_absolute() {
            Location::Local(PathBuf::from(entered))
        } else if entered.contains("://") || current.local_path().is_none() {
            self.set_status(crate::tr!(
                "Введите полный путь или сетевой адрес, например smb://сервер/папка, sftp://… или dav://… (без пароля)."
            ));
            return;
        } else if let Location::Local(path) = current {
            Location::Local(path.join(entered))
        } else {
            unreachable!()
        };
        self.set_status(crate::tr!(NAV_HINT));
        if self
            .preferences
            .settings
            .get(crate::settings::OptionId::CompletePaths)
            && self
                .preferences
                .settings
                .get(crate::settings::OptionId::CompleteNames)
        {
            if let Location::Local(path) = dest {
                let ticket = self.panes[i].advance_navigation();
                let weak = Rc::downgrade(self);
                let check = path.clone();
                glib::spawn_future_local(async move {
                    let is_file = gio::spawn_blocking(move || {
                        fs::metadata(check).is_ok_and(|meta| meta.is_file())
                    })
                    .await;
                    if let Some(state) = weak.upgrade() {
                        if state.panes[i].navigation_request.get() != ticket
                            || !state.can_navigate()
                        {
                            return;
                        }
                        if matches!(is_file, Ok(true)) {
                            state.launch_file(gio::File::for_path(&path), path_label(&path));
                        } else {
                            state.navigate(i, Location::Local(path));
                        }
                        state.focus_pane(i);
                    }
                });
                return;
            }
        }
        self.navigate(i, dest);
        self.focus_pane(i);
    }

    fn go_up(self: &Rc<Self>, i: usize) {
        let parent = self.panes[i]
            .location
            .borrow()
            .as_ref()
            .and_then(Location::parent);
        if let Some(parent) = parent {
            self.navigate(i, parent);
            self.focus_pane(i);
        }
    }

    fn open_row(self: &Rc<Self>, i: usize, row: u32) {
        if !self.can_navigate() || self.panes[i].loading.get() {
            return;
        }
        if self.panes[i].is_parent_row(row) {
            self.go_up(i);
            return;
        }
        let Some(entry) = self.panes[i].item(row) else {
            return;
        };
        let path = match entry.location {
            Location::Archive(index, path) => {
                match entry.kind {
                    Kind::Directory => self.navigate(i, Location::Archive(index, path)),
                    Kind::File => archive_panel::preview(self, index, path),
                    _ => self.set_status(crate::tr!("Этот объект архива нельзя открыть.")),
                }
                return;
            }
            Location::Remote(uri) => {
                match entry.kind {
                    Kind::Directory | Kind::Network => self.navigate(i, Location::Remote(uri)),
                    Kind::File => self.launch_file(uri.file(), Location::Remote(uri).label()),
                    _ => self.set_status(crate::tr!("Этот сетевой объект нельзя открыть.")),
                }
                return;
            }
            Location::Local(path) => {
                if let Some(identity) = entry
                    .identity
                    .filter(|_| entry.kind == Kind::File && crate::archive::supported(&path))
                {
                    archive_panel::open(self, i, path, identity);
                    return;
                }
                path
            }
            Location::Results(_) => return,
        };
        let request = self.panes[i].request.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let query = path.clone();
            let result = gio::spawn_blocking(move || fs::metadata(query)).await;
            let Some(state) = weak.upgrade() else {
                return;
            };
            if state.panes[i].request.get() != request || !state.can_navigate() {
                return;
            }
            match result {
                Ok(Ok(metadata)) if metadata.is_dir() => state.navigate(i, Location::Local(path)),
                Ok(Ok(metadata)) if metadata.is_file() => {
                    state.launch_file(gio::File::for_path(&path), path_label(&path))
                }
                Ok(Ok(_)) => {
                    state.set_status(crate::tr!("Этот тип файла не поддерживает открытие."))
                }
                Ok(Err(error)) => state.set_status(&crate::trf!(
                    "Не удалось открыть {}: {error}",
                    path_label(&path),
                    error = error
                )),
                Err(_) => state.set_status(crate::tr!("Сбой фонового открытия файла.")),
            }
        });
    }

    fn launch_file(self: &Rc<Self>, file: gio::File, label: String) {
        let context = self
            .window
            .upgrade()
            .map(|window| RootExt::display(&window).app_launch_context());
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Err(error) =
                gio::AppInfo::launch_default_for_uri_future(&file.uri(), context.as_ref()).await
            {
                if let Some(state) = weak.upgrade() {
                    state.set_status(&crate::trf!(
                        "Не удалось открыть {label}: {error}",
                        label = label,
                        error = error
                    ));
                }
            }
        });
    }

    fn action(self: &Rc<Self>, action: Action) {
        if matches!(action, Action::View | Action::Edit) {
            if action == Action::Edit && self.file_operations_busy() {
                return;
            }
            let panel = &self.panes[self.active.get()];
            if !panel.loading.get() {
                if let Some((path, identity)) = panel.document_target() {
                    context_menu::document(self, path, identity, action == Action::Edit);
                } else if let (Action::View, Some(Location::Archive(index, path))) =
                    (action, panel.document_entry().map(|entry| entry.location))
                {
                    archive_panel::preview(self, index, path);
                } else {
                    self.set_status(crate::tr!("Поставьте курсор на локальный файл."));
                }
            }
            return;
        }
        if action == Action::Copy && !self.can_navigate()
            || action != Action::Copy && self.file_operations_busy()
        {
            return;
        }
        let i = self.active.get();
        let here = &self.panes[i];
        if here.loading.get() {
            return;
        }
        if action == Action::Copy {
            let current = here.location.borrow().clone();
            if let Some(current @ Location::Archive(..)) = current.as_ref() {
                archive_panel::confirm_copy(self, i, current);
                return;
            }
            let peer = &self.panes[1 - i];
            let target = peer.location.borrow().clone();
            if accepts_network_copy(current.as_ref(), target.as_ref()) && !peer.loading.get() {
                self.confirm_network_copy(here, current.unwrap(), target.unwrap());
                return;
            }
        }
        let current = here.location.borrow().clone();
        if let Some(current) = current
            .as_ref()
            .filter(|location| location.is_transfer_remote())
        {
            remote_actions::start(self, i, current, action);
            return;
        }
        let Some(current) = current.filter(|location| location.is_local_source()) else {
            self.set_status(crate::tr!(
                "Файловые операции доступны только в локальных каталогах."
            ));
            return;
        };
        if matches!(action, Action::NewFolder) {
            if let Some(parent) = here.local_dir() {
                self.new_folder(parent);
            }
            return;
        }
        let paths = here.selected_files();
        if paths.is_empty() {
            self.set_status(crate::tr!("Сначала выделите файлы или папки."));
            return;
        }
        let (job, title, details, caption) = match action {
            Action::Copy | Action::Move => {
                let peer = &self.panes[1 - i];
                if peer.loading.get() {
                    self.set_status(crate::tr!("Дождитесь загрузки соседней панели."));
                    return;
                }
                let Some(target) = peer.local_dir() else {
                    self.set_status(crate::tr!(
                        "Откройте локальный каталог назначения в соседней панели."
                    ));
                    return;
                };
                if current.local_path() == Some(target.as_path()) {
                    self.set_status(crate::tr!("Откройте другой каталог в соседней панели."));
                    return;
                }
                let directory = match files::DirectoryIdentity::from_path(&target) {
                    Ok(directory) => directory,
                    Err(error) => {
                        self.set_status(&error.to_string());
                        return;
                    }
                };
                let mut details = crate::trf!("Куда: {}", path_label(&target));
                if matches!(action, Action::Copy) {
                    details.push_str(crate::tr!("\nПри совпадении имён появится выбор действия."));
                    (
                        Job::Copy {
                            target,
                            directory,
                            intent: files::CopyIntent::Ordinary,
                        },
                        crate::tr!("Копировать"),
                        details,
                        crate::tr!("Копировать"),
                    )
                } else {
                    details.push_str(crate::tr!("\nСуществующие файлы не будут заменены."));
                    details.push_str(crate::tr!("\nМежду томами программа сначала создаст копию, затем попробует отправить неизменённый оригинал в корзину."));
                    (
                        Job::Move { target, directory },
                        crate::tr!("Переместить"),
                        details,
                        crate::tr!("Переместить"),
                    )
                }
            }
            Action::Trash => (
                Job::Trash,
                crate::tr!("Отправить в корзину"),
                crate::tr!("Если корзина недоступна, файлы останутся на месте.").into(),
                crate::tr!("В корзину"),
            ),
            Action::NewFolder | Action::View | Action::Edit => unreachable!(),
        };
        let name = if paths.len() == 1 {
            files::display(paths[0].0.file_name().unwrap_or_default())
        } else {
            crate::trf!("объектов: {}", paths.len())
        };
        let weak = Rc::downgrade(self);
        let caption = if action == Action::Copy && self.copying.get() {
            crate::tr!("В очередь")
        } else {
            caption
        };
        let size_paths = (matches!(action, Action::Copy | Action::Trash)
            && self
                .preferences
                .settings
                .get(crate::settings::OptionId::ActionSize))
        .then(|| {
            paths
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>()
        });
        let detail = crate::trf!("Откуда: {}\n{details}", current.label(), details = details);
        let dialog = self.confirm(
            &format!("{title} — {name}?"),
            &detail,
            caption,
            matches!(action, Action::Trash),
            action == Action::Copy,
            move || {
                if let Some(state) = weak.upgrade() {
                    let items = paths
                        .iter()
                        .map(|(path, identity)| (Location::Local(path.clone()), Some(*identity)))
                        .collect();
                    if action == Action::Copy {
                        state.enqueue_copy(job.clone(), items, &name);
                    } else {
                        state.start_job(job.clone(), items);
                    }
                }
            },
        );
        if let (Some(paths), Some(dialog)) = (size_paths, dialog) {
            dialog.set_secondary_text(Some(&crate::trf!(
                "{detail}\nПодсчитываю размер…",
                detail = detail
            )));
            let weak = dialog.downgrade();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || files::tree_size(&paths)).await;
                let size = match result {
                    Ok(Ok(bytes)) => crate::trf!("Размер: {}", crate::panel::size_text(bytes)),
                    _ => crate::tr!("Не удалось подсчитать размер.").into(),
                };
                if let Some(dialog) = weak.upgrade() {
                    dialog.set_secondary_text(Some(&format!("{detail}\n{size}")));
                }
            });
        }
    }

    fn confirm(
        &self,
        title: &str,
        detail: &str,
        caption: &str,
        destructive: bool,
        offer_queue: bool,
        apply: impl Fn() + 'static,
    ) -> Option<gtk::MessageDialog> {
        let window = self.window.upgrade()?;
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&window)
            .modal(true)
            .title(title)
            .text(title)
            .secondary_text(detail)
            .build();
        dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
        let queue_response = if offer_queue && !self.copying.get() {
            dialog.add_button(crate::tr!("F2 В очередь"), gtk::ResponseType::Other(1));
            gtk::ResponseType::Other(1)
        } else {
            gtk::ResponseType::Accept
        };
        let button = dialog.add_button(caption, gtk::ResponseType::Accept);
        button.add_css_class(if destructive {
            "destructive-action"
        } else {
            "suggested-action"
        });
        dialog.set_default_response(gtk::ResponseType::Cancel);
        if offer_queue {
            let keys = gtk::EventControllerKey::new();
            let weak = dialog.downgrade();
            keys.connect_key_pressed(move |_, key, _, _| {
                if key == gdk::Key::F2 {
                    if let Some(dialog) = weak.upgrade() {
                        dialog.response(queue_response);
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            dialog.add_controller(keys);
        }
        dialog.connect_response(move |dialog, response| {
            dialog.close();
            if matches!(
                response,
                gtk::ResponseType::Accept | gtk::ResponseType::Other(1)
            ) {
                apply();
            }
        });
        dialog.present();
        Some(dialog)
    }

    fn new_folder(self: &Rc<Self>, parent: PathBuf) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .title(crate::tr!("Новая папка"))
            .transient_for(&window)
            .default_width(380)
            .modal(true)
            .build();
        dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
        let create = dialog.add_button(crate::tr!("Создать"), gtk::ResponseType::Accept);
        create.add_css_class("suggested-action");
        create.set_sensitive(false);
        dialog.set_default_response(gtk::ResponseType::Accept);
        let content = dialog.content_area();
        content.set_spacing(8);
        content.set_margin_top(14);
        content.set_margin_bottom(14);
        content.set_margin_start(16);
        content.set_margin_end(16);
        let location = gtk::Label::builder()
            .label(path_label(&parent))
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::Start)
            .build();
        let input = gtk::Entry::builder()
            .activates_default(true)
            .placeholder_text(crate::tr!("Имя папки"))
            .build();
        input.update_property(&[gtk::accessible::Property::Label(crate::tr!("Имя папки"))]);
        input.connect_changed(move |input| {
            let name = input.text();
            create.set_sensitive(
                !name.trim().is_empty()
                    && !matches!(name.as_str(), "." | "..")
                    && !name.contains('/'),
            );
        });
        content.append(&location);
        content.append(&input);
        let weak = Rc::downgrade(self);
        let weak_input = input.downgrade();
        dialog.connect_response(move |dialog, response| {
            let name = weak_input.upgrade().map(|input| input.text().to_string());
            dialog.close();
            if let (gtk::ResponseType::Accept, Some(state), Some(name)) =
                (response, weak.upgrade(), name)
            {
                let path = parent.join(&name);
                state.start_job(
                    Job::NewFolder {
                        parent: parent.clone(),
                        name,
                    },
                    vec![(Location::Local(path), None)],
                );
            }
        });
        dialog.present();
        input.grab_focus();
    }

    fn show_error(&self, title: &str, detail: &str, modal: bool) {
        if let Some(window) = self.window.upgrade() {
            let dialog = gtk::MessageDialog::builder()
                .transient_for(&window)
                .modal(modal)
                .message_type(gtk::MessageType::Error)
                .buttons(gtk::ButtonsType::Close)
                .text(title)
                .secondary_text(detail)
                .build();
            dialog.connect_response(|dialog, _| dialog.close());
            dialog.present();
        }
    }
}
