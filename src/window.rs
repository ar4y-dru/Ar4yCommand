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
mod file_menu;
mod file_shelf;
mod inline_preview;
mod live_panels;
mod network_copy;
mod network_download;
mod network_favorites;
mod preferences;
mod recovery;
mod remote_actions;
mod rename_undo;
mod search_dialog;
mod shortcuts;
mod system_actions;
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
            JobError::Other("Операция доступна только для локальных файлов.".into())
        })?;
        if let Some(identity) = identity {
            identity
                .verify(path)
                .map_err(|error| JobError::Other(error.to_string()))?;
        }
        let mut update = |name: &std::ffi::OsStr, copied, total| {
            let mut current = progress.file.lock().unwrap();
            if copied == 0 {
                *current = Some(FileProgress {
                    name: files::display(name),
                    copied,
                    total,
                });
            } else if let Some(file) = current.as_mut() {
                file.copied = copied;
            }
        };
        let record_stage =
            |path: &Path| progress.record_stage(recovery::Stage::Local(path.to_owned()));
        let mut control = files::TransferControl {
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
                io::Error::other(format!(
                    "Не удалось записать временный объект в журнал: {error}"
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
                        message.push_str(
                            "\nМог остаться временный каталог. Проверьте журнал операций.",
                        );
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
    Navigate(u64),
    Tab { select: usize, close_previous: bool },
    Linked(Folder),
}

struct Commander {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    panes: [Panel; 2],
    actions: [gtk::Button; 6],
    bindings: RefCell<[shortcuts::Binding; shortcuts::COMMANDS.len()]>,
    places: [gtk::Button; 6],
    destinations: [Location; 6],
    status: gtk::Label,
    progress: gtk::ProgressBar,
    current_copy: gtk::Label,
    file_progress: gtk::ProgressBar,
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
    copy_queue: RefCell<VecDeque<QueuedCopy>>,
    queue_store: Option<copy_queue::Store>,
    confirmed_close: Cell<bool>,
    copy_policy: Arc<Mutex<Option<files::CopyChoice>>>,
    job_history: RefCell<VecDeque<Rc<JobHistory>>>,
    recovery_notes: RefCell<Vec<recovery::Note>>,
    recovery_warning: RefCell<Option<String>>,
    preferences: preferences::Preferences,
    workspaces: workspaces::Controls,
    system_actions: system_actions::SystemActions,
    clipboard_transfer: RefCell<Option<context_menu::Transfer>>,
    shelf: file_shelf::Shelf,
    last_rename: RefCell<Option<Arc<crate::file_commands::RenameUndo>>>,
    directory_watches: [RefCell<Option<live_panels::Watch>>; 2],
    reveal: [RefCell<Option<PathBuf>>; 2],
    home: PathBuf,
}

pub fn build(app: &gtk::Application) {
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
    refresh.set_tooltip_text(Some("Обновить обе панели (Ctrl+R)"));
    refresh.update_property(&[gtk::accessible::Property::Label("Обновить обе панели")]);
    let hidden = gtk::ToggleButton::with_label("Скрытые файлы");
    hidden.set_tooltip_text(Some(
        "Показать или скрыть файлы с точкой в начале имени (Ctrl+H)",
    ));
    header.pack_start(&refresh);
    header.pack_end(&hidden);
    window.set_titlebar(Some(&header));

    let panes = [Panel::new("Левая панель"), Panel::new("Правая панель")];
    let home = glib::home_dir();
    let destinations = Place::ALL.map(|place| place.location(&home));
    let (rail, places) = places_rail(window.upcast_ref());
    let right = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    right.append(&rail);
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
    let rail_ref = rail.downgrade();
    split.add_tick_callback(move |split, _| {
        let Some(rail) = rail_ref.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if split.width() <= 0 || rail.width() <= 0 {
            return glib::ControlFlow::Continue;
        }
        if !split.is_position_set() {
            split.set_position((split.width() - rail.width()) / 2);
        }
        glib::ControlFlow::Break
    });
    let preview = inline_preview::InlinePreview::new(&split);
    header.pack_end(&preview.toggle);
    content.append(&preview.layout);

    let strip = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    strip.set_homogeneous(true);
    strip.add_css_class("action-strip");
    let actions = [
        action_button("F3", "Просмотр"),
        action_button("F4", "Правка"),
        action_button("F5", "Копировать"),
        action_button("F6", "Переместить"),
        action_button("F7", "Новая папка"),
        action_button("F8", "В корзину"),
    ];
    for button in &actions {
        strip.append(button);
    }
    content.append(&strip);
    let status = gtk::Label::new(Some(NAV_HINT));
    status.set_xalign(0.0);
    status.set_ellipsize(pango::EllipsizeMode::End);
    status.add_css_class("app-status");
    status.set_hexpand(true);
    let progress = gtk::ProgressBar::new();
    progress.set_show_text(true);
    progress.set_hexpand(true);
    progress.set_visible(false);
    let cancel = gtk::Button::with_label("Отменить");
    cancel.set_visible(false);
    let current_copy = gtk::Label::new(None);
    current_copy.set_xalign(0.0);
    current_copy.set_ellipsize(pango::EllipsizeMode::Middle);
    current_copy.set_visible(false);
    let queue_button = gtk::MenuButton::builder().visible(false).build();
    let pause = gtk::Button::with_label("Пауза");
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
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.append(&status);
    content.append(&footer);
    let preferences = preferences::Preferences::new(&content, &split, &strip, &rail, &panes);
    let workspaces = workspaces::Controls::new(&preferences.settings);
    let bindings = RefCell::new(shortcuts::load(&preferences.settings));
    preferences.restore_layout(&window, &panes);
    window.set_child(Some(&content));

    let (queue_store, queue, queue_warning) = match copy_queue::Store::open() {
        Ok((store, queue)) => (Some(store), queue, None),
        Err(error) => (
            None,
            VecDeque::new(),
            Some(format!(
                "Не удалось открыть очередь и журнал восстановления: {error}. Задания доступны только в этом окне."
            )),
        ),
    };
    let restored = queue.len();
    let state = Rc::new(Commander {
        window: window.downgrade(),
        panes,
        actions,
        bindings,
        places,
        destinations,
        status,
        progress,
        current_copy,
        file_progress,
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
        paused: Cell::new(restored != 0),
        active_copy: RefCell::new(None),
        copy_queue: RefCell::new(queue),
        queue_store,
        confirmed_close: Cell::new(false),
        copy_policy: Default::default(),
        job_history: RefCell::new(VecDeque::new()),
        recovery_notes: Default::default(),
        recovery_warning: RefCell::new(queue_warning.clone()),
        preferences,
        workspaces,
        system_actions: Default::default(),
        clipboard_transfer: RefCell::new(None),
        shelf: Default::default(),
        last_rename: Default::default(),
        directory_watches: Default::default(),
        reveal: Default::default(),
        home,
    });
    for button in [
        file_menu::build(&state, &window),
        workspaces::menu(&state, &window),
        preferences::menu(&state, &window),
    ] {
        style_menu(&button);
        header.pack_start(&button);
    }
    rail.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    rail.append(&workspaces::link_toggle());
    content.prepend(&system_actions::menu(&state, &window));
    state.connect(&window);
    state.refresh_recovery();
    state.update_queue();
    if let Some(warning) = queue_warning {
        state.set_status(&warning);
    } else if state.has_recovery() {
        state.set_status("В журнале операций есть записи для проверки.");
    } else if restored != 0 {
        state.set_status(&format!(
            "Сохранённые задания: {restored}. Нажмите «Продолжить», чтобы запустить очередь."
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
}

fn style_menu(button: &gtk::MenuButton) {
    if let Some(popover) = button.popover() {
        popover.set_has_arrow(false);
        popover.add_css_class("window-menu");
    }
}

fn places_rail(window: &gtk::Widget) -> (gtk::Box, [gtk::Button; 6]) {
    let rail = gtk::Box::new(gtk::Orientation::Vertical, 3);
    rail.add_css_class("places-rail");
    rail.update_property(&[gtk::accessible::Property::Label("Быстрые переходы")]);
    let icons = gtk::IconTheme::for_display(&window.display());
    let mut index = 0;
    let buttons = Place::ALL.map(|place| {
        index += 1;
        if matches!(place, Place::Network) {
            rail.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        let (colored, symbolic) = place.icon();
        let image = gtk::Image::from_icon_name(if icons.has_icon(colored) {
            colored
        } else {
            symbolic
        });
        image.set_pixel_size(20);
        let button = gtk::Button::builder()
            .child(&image)
            .focus_on_click(false)
            .build();
        button.add_css_class("flat");
        let hint = format!("{} (Alt+{index})", place.label());
        button.set_tooltip_text(Some(&hint));
        button.update_property(&[gtk::accessible::Property::Label(&hint)]);
        rail.append(&button);
        button
    });
    (rail, buttons)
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
) -> Result<locations::Listing, String> {
    match location {
        Location::Local(path) => gio::spawn_blocking(move || match linked {
            Some(Folder::Local(root)) => files::scan_within(&path, hidden, Some(&root)),
            _ => files::scan(&path, hidden),
        })
        .await
        .map_err(|_| "Сбой фонового чтения каталога.".to_owned())?
        .map_err(|error| error.to_string()),
        Location::Results(results) => gio::spawn_blocking(move || files::scan_results(results))
            .await
            .map_err(|_| "Не удалось открыть результаты поиска.".into()),
        Location::Archive(index, folder) => {
            gio::spawn_blocking(move || index.listing(folder, hidden))
                .await
                .map_err(|_| "Не удалось прочитать папку внутри архива.".to_owned())?
                .map_err(|error| error.to_string())
        }
        Location::Remote(uri) => {
            locations::scan_remote(uri, hidden, linked.is_none().then_some(window))
                .await
                .map_err(|error| {
                    if error.matches(gio::IOErrorEnum::NotSupported) {
                        "Сетевой протокол недоступен. Проверьте, что установлены модули GVfs."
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
        // The window owns this handler and thereby keeps the controller alive. All other handlers use weak refs.
        let state = self.clone();
        window.connect_close_request(move |window| {
            if state.busy.get() {
                state.set_status("Дождитесь завершения файловой операции.");
                glib::Propagation::Stop
            } else if state.system_actions.keep_window_open() {
                state.set_status(
                    "Окно должно оставаться открытым до завершения системного таймера.",
                );
                glib::Propagation::Stop
            } else {
                let transient = state.transient_queued();
                if transient != 0 && !state.confirmed_close.get() {
                    let weak_window = window.downgrade();
                    let weak = Rc::downgrade(&state);
                    state.confirm(
                        "Закрыть окно с незавершённой очередью?",
                        &format!(
                            "Заданий, которые не сохранятся до следующего запуска: {transient}."
                        ),
                        "Закрыть",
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
                    state.set_status(
                        "Копирование на паузе. Нажмите «Продолжить», чтобы возобновить.",
                    );
                } else if !state.start_next_copy() && state.copying.get() {
                    state.set_status("Продолжаю копирование…");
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
            let weak = Rc::downgrade(self);
            pane.up.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.go_up(i);
                }
            });

            let weak = Rc::downgrade(self);
            pane.selection.connect_selection_changed(move |_, _, _| {
                if let Some(state) = weak.upgrade() {
                    state.panes[i].update_info();
                    state.update_buttons();
                }
            });
            let weak = Rc::downgrade(self);
            pane.selection.connect_items_changed(move |_, _, _, _| {
                if let Some(state) = weak.upgrade() {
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
        for (index, button) in self.places.iter().enumerate() {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.open_place(index);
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
        let idle = !self.busy.get();
        let current = panel.location.borrow();
        let other = peer.location.borrow();
        let local = |loc: &Option<Location>| matches!(loc, Some(Location::Local(_)));
        let can_navigate = self.can_navigate();
        let ready = can_navigate
            && !panel.loading.get()
            && current.as_ref().is_some_and(Location::is_local_source);
        let selected = ready && !panel.selection.selection().is_empty();
        let transfer = selected && !peer.loading.get() && local(&other) && *current != *other;
        let file = !panel.loading.get() && panel.document_target().is_some();
        let archive = !panel.loading.get() && matches!(*current, Some(Location::Archive(..)));
        let remote =
            !panel.loading.get() && current.as_ref().is_some_and(Location::is_transfer_remote);
        let remote_selection = remote && !panel.selection.selection().is_empty();
        for (button, enabled) in self.actions.iter().zip([
            file || archive && panel.document_entry().is_some(),
            idle && file,
            transfer
                || can_navigate
                    && archive
                    && !peer.loading.get()
                    && local(&other)
                    && !panel.selection.selection().is_empty()
                || (can_navigate
                    && !panel.loading.get()
                    && !peer.loading.get()
                    && !panel.selection.selection().is_empty()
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
        for (button, destination) in self.places.iter().zip(&self.destinations) {
            button.set_sensitive(can_navigate);
            if current.as_ref() == Some(destination) {
                button.add_css_class("current-place");
            } else {
                button.remove_css_class("current-place");
            }
        }
        self.refresh
            .set_sensitive(can_navigate && self.panes.iter().all(|p| !p.loading.get()));
        self.hidden.set_sensitive(self.refresh.is_sensitive());
        workspaces::update_buttons(self);
        rename_undo::update_action(self);
    }

    fn can_navigate(&self) -> bool {
        (!self.busy.get() || self.copying.get()) && !self.workspaces.is_restoring()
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
        self.set_status(NAV_HINT);
        self.navigate(i, self.destinations[index].clone());
        self.focus_pane(i);
    }

    fn load(self: &Rc<Self>, i: usize, location: Location) {
        self.load_with(i, location, LoadIntent::Independent);
    }

    fn navigate(self: &Rc<Self>, i: usize, location: Location) {
        if !self.can_navigate() {
            return;
        }
        let serial = workspaces::navigation_started(self);
        self.load_with(i, location, LoadIntent::Navigate(serial));
    }

    fn invalidate_load(self: &Rc<Self>, i: usize) -> u64 {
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
        let request = self.invalidate_load(i);
        self.set_loading(i, true);
        pane.update_info();
        self.update_buttons();
        let hidden = self.hidden.is_active();
        let label = location.label();
        let weak = Rc::downgrade(self);
        let window = self.window.clone();
        let task = glib::spawn_future_local(async move {
            let linked = match &intent {
                LoadIntent::Linked(root) => Some(root.clone()),
                _ => None,
            };
            let result = read_location(location, hidden, window, linked).await;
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
                    state.install_listing(i, listing);
                }
                Err(error) => {
                    state.reveal[i].borrow_mut().take();
                    let prefix = if matches!(intent, LoadIntent::Linked(_)) {
                        "не удалось открыть парную папку"
                    } else {
                        "не удалось открыть"
                    };
                    state.set_status(&format!("{}: {prefix} {label}: {error}", pane.name));
                    if let Some(current) = pane.location.borrow().as_ref() {
                        pane.address.set_text(&current.label());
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

    fn install_listing(self: &Rc<Self>, i: usize, listing: locations::Listing) {
        let pane = &self.panes[i];
        if listing.vanished != 0 {
            self.set_status("Во время чтения каталог изменился. Ctrl+R — обновить.");
        }
        // A refresh may return early without rebuilding the panel, but an
        // explicit navigation must replace any address the user just typed.
        pane.address.set_text(&listing.location.label());
        pane.set_listing(listing);
        live_panels::watch(self, i);
        if let Some(path) = self.reveal[i].borrow_mut().take() {
            pane.select_path(&path);
        }
        preferences::location_changed(self, i);
    }

    fn refresh(self: &Rc<Self>) {
        if self.panes.iter().any(|pane| pane.loading.get()) {
            return;
        }
        for (i, pane) in self.panes.iter().enumerate() {
            let location = pane
                .location
                .borrow()
                .clone()
                .unwrap_or_else(|| Location::Local(self.home.clone()));
            self.load(i, location);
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
            self.set_status(
                "Введите полный путь или сетевой адрес, например smb://сервер/папка (без пароля).",
            );
            return;
        } else if let Location::Local(path) = current {
            Location::Local(path.join(entered))
        } else {
            unreachable!()
        };
        self.set_status(NAV_HINT);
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
                let ticket = self.panes[i].request.get();
                let weak = Rc::downgrade(self);
                let check = path.clone();
                glib::spawn_future_local(async move {
                    let is_file = gio::spawn_blocking(move || {
                        fs::metadata(check).is_ok_and(|meta| meta.is_file())
                    })
                    .await;
                    if let Some(state) = weak.upgrade() {
                        if state.panes[i].request.get() != ticket || !state.can_navigate() {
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
        let Some(entry) = self.panes[i].item(row) else {
            return;
        };
        let path = match entry.location {
            Location::Archive(index, path) => {
                match entry.kind {
                    Kind::Directory => self.navigate(i, Location::Archive(index, path)),
                    Kind::File => archive_panel::preview(self, index, path),
                    _ => self.set_status("Этот объект архива нельзя открыть."),
                }
                return;
            }
            Location::Remote(uri) => {
                match entry.kind {
                    Kind::Directory | Kind::Network => self.navigate(i, Location::Remote(uri)),
                    Kind::File => self.launch_file(uri.file(), Location::Remote(uri).label()),
                    _ => self.set_status("Этот сетевой объект нельзя открыть."),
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
                Ok(Ok(_)) => state.set_status("Этот тип файла не поддерживает открытие."),
                Ok(Err(error)) => state.set_status(&format!(
                    "Не удалось открыть {}: {error}",
                    path_label(&path)
                )),
                Err(_) => state.set_status("Сбой фонового открытия файла."),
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
                    state.set_status(&format!("Не удалось открыть {label}: {error}"));
                }
            }
        });
    }

    fn action(self: &Rc<Self>, action: Action) {
        if matches!(action, Action::View | Action::Edit) {
            if action == Action::Edit && self.busy.get() {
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
                    self.set_status("Поставьте курсор на локальный файл.");
                }
            }
            return;
        }
        if self.busy.get() && !(self.copying.get() && action == Action::Copy) {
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
            self.set_status("Файловые операции доступны только в локальных каталогах.");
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
            self.set_status("Сначала выделите файлы или папки.");
            return;
        }
        let (job, title, details, caption) = match action {
            Action::Copy | Action::Move => {
                let peer = &self.panes[1 - i];
                if peer.loading.get() {
                    self.set_status("Дождитесь загрузки соседней панели.");
                    return;
                }
                let Some(target) = peer.local_dir() else {
                    self.set_status("Откройте локальный каталог назначения в соседней панели.");
                    return;
                };
                if current.local_path() == Some(target.as_path()) {
                    self.set_status("Откройте другой каталог в соседней панели.");
                    return;
                }
                let directory = match files::DirectoryIdentity::from_path(&target) {
                    Ok(directory) => directory,
                    Err(error) => {
                        self.set_status(&error.to_string());
                        return;
                    }
                };
                let mut details = format!("Куда: {}", path_label(&target));
                if matches!(action, Action::Copy) {
                    details.push_str("\nПри совпадении имён появится выбор действия.");
                    (
                        Job::Copy {
                            target,
                            directory,
                            intent: files::CopyIntent::Ordinary,
                        },
                        "Копировать",
                        details,
                        "Копировать",
                    )
                } else {
                    details.push_str("\nСуществующие файлы не будут заменены.");
                    details.push_str("\nМежду томами программа сначала создаст копию, затем попробует отправить неизменённый оригинал в корзину.");
                    (
                        Job::Move { target, directory },
                        "Переместить",
                        details,
                        "Переместить",
                    )
                }
            }
            Action::Trash => (
                Job::Trash,
                "Отправить в корзину",
                "Если корзина недоступна, файлы останутся на месте.".into(),
                "В корзину",
            ),
            Action::NewFolder | Action::View | Action::Edit => unreachable!(),
        };
        let name = if paths.len() == 1 {
            files::display(paths[0].0.file_name().unwrap_or_default())
        } else {
            format!("объектов: {}", paths.len())
        };
        let weak = Rc::downgrade(self);
        let caption = if action == Action::Copy && self.copying.get() {
            "В очередь"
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
        let detail = format!("Откуда: {}\n{details}", current.label());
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
            dialog.set_secondary_text(Some(&format!("{detail}\nПодсчитываю размер…")));
            let weak = dialog.downgrade();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || files::tree_size(&paths)).await;
                let size = match result {
                    Ok(Ok(bytes)) => format!("Размер: {}", crate::panel::size_text(bytes)),
                    _ => "Не удалось подсчитать размер.".into(),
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
        dialog.add_button("Отмена", gtk::ResponseType::Cancel);
        let queue_response = if offer_queue && !self.copying.get() {
            dialog.add_button("F2 В очередь", gtk::ResponseType::Other(1));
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

    fn enqueue_copy(self: &Rc<Self>, job: Job, items: Vec<JobItem>, name: &str) {
        let target = job.copy_destination().expect("copy job");
        self.push_copy(QueuedCopy {
            label: format!("{name} → {target}"),
            job,
            items,
        });
    }

    fn push_copy(self: &Rc<Self>, copy: QueuedCopy) {
        let _ = self.push_copies(vec![copy]);
    }

    fn push_copies(self: &Rc<Self>, copies: Vec<QueuedCopy>) -> Result<(), Vec<QueuedCopy>> {
        let start = self.copy_queue.borrow().len();
        // An interrupted active batch may need to return to the waiting list.
        let reserved = usize::from(
            self.queue_store
                .as_ref()
                .is_some_and(copy_queue::Store::has_active),
        );
        if start + copies.len() + reserved > copy_queue::MAX_PENDING {
            self.show_error(
                "Недостаточно места в очереди",
                "Выберите меньше объектов, уберите задания из очереди или дождитесь их завершения.",
                true,
            );
            return Err(copies);
        }
        self.copy_queue.borrow_mut().extend(copies);
        if let Err(error) = self.persist_queue() {
            let copies = self.copy_queue.borrow_mut().drain(start..).collect();
            self.show_error("Не удалось сохранить очередь", &error.to_string(), true);
            return Err(copies);
        }
        self.update_queue();
        self.start_next_copy();
        Ok(())
    }

    fn set_pause(&self, paused: bool) {
        self.paused.set(paused);
        if let Some(active) = self.active_copy.borrow().as_ref() {
            active.set_paused(paused);
        }
        self.update_pause();
    }

    fn update_pause(&self) {
        let paused = self.paused.get();
        self.pause.set_label(if paused {
            "Продолжить"
        } else {
            "Пауза"
        });
        self.pause
            .set_visible(self.copying.get() || paused && self.has_waiting_copy());
    }

    fn has_waiting_copy(&self) -> bool {
        !self.copy_queue.borrow().is_empty()
            || self
                .queue_store
                .as_ref()
                .is_some_and(copy_queue::Store::has_active)
    }

    fn update_queue(self: &Rc<Self>) {
        self.update_pause();
        while let Some(row) = self.queue_rows.first_child() {
            self.queue_rows.remove(&row);
        }
        let queue = self.copy_queue.borrow();
        let has_history = !self.job_history.borrow().is_empty() || self.has_recovery();
        self.queue_button
            .set_visible(!queue.is_empty() || has_history);
        self.queue_button.set_label(&if queue.is_empty() {
            "Журнал операций".into()
        } else {
            format!("В очереди: {}", queue.len())
        });
        let transient = self.transient_queued();
        if transient != 0 {
            let note = gtk::Label::new(Some(&format!("Только до закрытия окна: {transient}")));
            note.set_xalign(0.0);
            note.add_css_class("dim-label");
            self.queue_rows.append(&note);
        }
        for (index, copy) in queue.iter().enumerate() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let label = gtk::Label::builder()
                .label(&copy.label)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(pango::EllipsizeMode::Middle)
                .max_width_chars(55)
                .tooltip_text(&copy.label)
                .build();
            row.append(&label);
            let remove = gtk::Button::from_icon_name("list-remove-symbolic");
            remove.set_tooltip_text(Some("Убрать задание из очереди"));
            remove.update_property(&[gtk::accessible::Property::Label(
                "Убрать задание из очереди",
            )]);
            let weak = Rc::downgrade(self);
            remove.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    let removed = state.copy_queue.borrow_mut().remove(index);
                    if let Err(error) = state.persist_queue() {
                        if let Some(copy) = removed {
                            state.copy_queue.borrow_mut().insert(index, copy);
                        }
                        state.show_error("Не удалось убрать задание", &error.to_string(), true);
                    }
                    state.update_queue();
                    if !state.has_waiting_copy() && !state.copying.get() {
                        state.set_pause(false);
                    }
                }
            });
            row.append(&remove);
            self.queue_rows.append(&row);
        }
        if has_history {
            let show = gtk::Button::with_label("Открыть журнал операций");
            let weak = Rc::downgrade(self);
            show.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.queue_button.popdown();
                    state.show_job_history();
                }
            });
            self.queue_rows.append(&show);
        }
    }

    fn show_job_history(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .title("Журнал операций")
            .transient_for(&window)
            .modal(true)
            .default_width(720)
            .default_height(420)
            .build();
        let rows = gtk::Box::new(gtk::Orientation::Vertical, 10);
        rows.set_margin_top(12);
        rows.set_margin_bottom(12);
        rows.set_margin_start(12);
        rows.set_margin_end(12);
        self.append_recovery(&rows, &dialog);
        for entry in self.job_history.borrow().iter() {
            let label = gtk::Label::builder()
                .label(&entry.description)
                .wrap(true)
                .selectable(true)
                .xalign(0.0)
                .build();
            rows.append(&label);
            for (index, (error, task)) in entry.retries.iter().enumerate() {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let label = gtk::Label::builder()
                    .label(error)
                    .wrap(true)
                    .xalign(0.0)
                    .hexpand(true)
                    .selectable(true)
                    .build();
                let resumes = task.borrow().as_ref().is_some_and(|copy| {
                    matches!(
                        copy.job,
                        Job::NetworkCopy {
                            resume: Some(_),
                            ..
                        }
                    )
                });
                let retry = gtk::Button::with_label(if resumes {
                    "Докачать"
                } else {
                    "Повторить"
                });
                retry.set_valign(gtk::Align::Center);
                retry.set_sensitive(task.borrow().is_some());
                let entry = Rc::clone(entry);
                let state = Rc::downgrade(self);
                let window = dialog.downgrade();
                retry.connect_clicked(move |_| {
                    if let Some(state) = state.upgrade() {
                        let slot = &entry.retries[index].1;
                        let task = slot.take();
                        if let Some(task) = task {
                            if let Err(mut tasks) = state.push_copies(vec![task]) {
                                slot.replace(tasks.pop());
                                return;
                            }
                            if let Some(window) = window.upgrade() {
                                window.close();
                            }
                        }
                    }
                });
                row.append(&label);
                row.append(&retry);
                rows.append(&row);
            }
            rows.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        if rows.first_child().is_none() {
            let empty = gtk::Label::new(Some("Записей пока нет."));
            empty.set_xalign(0.0);
            empty.add_css_class("dim-label");
            rows.append(&empty);
        }
        dialog.content_area().append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&rows)
                .build(),
        );
        dialog.add_button("Закрыть", gtk::ResponseType::Close);
        dialog.connect_response(|dialog, _| dialog.close());
        dialog.present();
    }

    fn start_next_copy(self: &Rc<Self>) -> bool {
        if self.busy.get() || self.paused.get() {
            return false;
        }
        if let Some(store) = self.queue_store.as_ref().filter(|store| store.has_active()) {
            // Normally open() and the worker resolve this reference. If a
            // checkpoint write failed, retry only from the explicit resume.
            let result = store.restore_active(&mut self.copy_queue.borrow_mut());
            if let Err(error) = result {
                self.set_pause(true);
                self.show_error("Не удалось восстановить очередь", &error.to_string(), true);
                return false;
            }
            self.refresh_recovery();
            self.update_queue();
        }
        let next = self.copy_queue.borrow_mut().pop_front();
        if let Some(copy) = next {
            let active = match self.queue_store.as_ref().map_or(Ok(None), |store| {
                store.begin(&copy, &self.copy_queue.borrow())
            }) {
                Ok(active) => active,
                Err(error) => {
                    self.copy_queue.borrow_mut().push_front(copy);
                    self.set_pause(true);
                    self.show_error("Не удалось сохранить очередь", &error.to_string(), true);
                    return false;
                }
            };
            self.update_queue();
            self.start_job_with_active(copy.job, copy.items, active);
            return true;
        }
        false
    }

    fn new_folder(self: &Rc<Self>, parent: PathBuf) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .title("Новая папка")
            .transient_for(&window)
            .default_width(380)
            .modal(true)
            .build();
        dialog.add_button("Отмена", gtk::ResponseType::Cancel);
        let create = dialog.add_button("Создать", gtk::ResponseType::Accept);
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
            .placeholder_text("Имя папки")
            .build();
        input.update_property(&[gtk::accessible::Property::Label("Имя папки")]);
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

    fn start_job(self: &Rc<Self>, job: Job, items: Vec<JobItem>) {
        self.start_job_with_active(job, items, None);
    }

    fn start_job_with_active(
        self: &Rc<Self>,
        job: Job,
        items: Vec<JobItem>,
        active: Option<String>,
    ) {
        if self.busy.replace(true) {
            return;
        }
        let copying = job.copy_destination().is_some();
        let transferring = copying || matches!(&job, Job::Move { .. });
        let remote_changed = copying || matches!(&job, Job::Remote(_));
        self.copying.set(copying);
        let count = items.len();
        let files = items
            .iter()
            .take(6)
            .map(|(path, _)| path.label())
            .collect::<Vec<_>>()
            .join("\n");
        let operation = match &job {
            Job::Copy { target, .. } => format!("Копирование в {}", path_label(target)),
            Job::NetworkCopy { target, .. } => format!("Копирование в {}", target.label()),
            Job::ArchiveCopy { target, .. } => format!("Извлечение в {}", path_label(target)),
            Job::Remote(action) => action.description(),
            Job::Move { target, .. } => format!("Перемещение в {}", path_label(target)),
            Job::Trash => "В корзину".into(),
            Job::NewFolder { .. } => "Создание папки".into(),
        };
        self.set_status(&format!("Выполняю операцию, объектов: {count}…"));
        self.update_buttons();
        let durable = active.is_some();
        let progress = Arc::new(JobProgress {
            policy: Arc::clone(&self.copy_policy),
            recovery: self.queue_store.as_ref().map(|store| {
                let journal = store.recovery();
                match active {
                    Some(id) => journal.start_with_id(id, operation.clone(), count),
                    None => journal.start(operation.clone(), count),
                }
            }),
            defer_recovery_finish: durable,
            ..JobProgress::default()
        });
        if copying {
            *self.active_copy.borrow_mut() = Some(Arc::clone(&progress));
        }
        self.update_pause();
        self.progress.set_fraction(0.0);
        self.progress
            .set_text(Some(&format!("Задание: 0 / {count} объектов")));
        self.progress.set_visible(true);
        self.current_copy.set_text("Подготовка операции…");
        self.current_copy.set_visible(transferring);
        self.file_progress.set_fraction(0.0);
        self.file_progress.set_text(Some("Текущий файл: 0%"));
        self.file_progress.set_visible(transferring);
        self.cancel.set_sensitive(true);
        self.cancel.set_visible(true);
        let cancellation = progress.clone();
        let weak = Rc::downgrade(self);
        let cancel_handler = self.cancel.connect_clicked(move |button| {
            cancellation.cancel();
            button.set_sensitive(false);
            if let Some(state) = weak.upgrade() {
                state.set_status(if transferring {
                    "Останавливаю операцию…"
                } else {
                    "Отмена после завершения текущего объекта…"
                });
            }
        });
        let updates = progress.clone();
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(state) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if let Some((conflict, sender)) = updates.conflict.lock().unwrap().take() {
                state.confirm_copy_conflict(conflict, sender);
            }
            let finished = updates.finished.load(Ordering::Relaxed);
            let staged_files = updates.staged_files.load(Ordering::Relaxed);
            state
                .progress
                .set_fraction(finished as f64 / count.max(1) as f64);
            let mut summary = format!("Задание: {finished} / {count} объектов");
            if staged_files > 0 {
                summary.push_str(&format!(" · Файлов в текущем объекте: {staged_files}"));
            }
            state.progress.set_text(Some(&summary));
            let file = updates.file.lock().unwrap();
            if let Some(file) = &*file {
                let fraction = if file.total == 0 {
                    1.0
                } else {
                    (file.copied as f64 / file.total as f64).min(1.0)
                };
                state.current_copy.set_text(&file.name);
                state.file_progress.set_fraction(fraction);
                state
                    .file_progress
                    .set_text(Some(&format!("Текущий файл: {:.0}%", fraction * 100.0)));
            }
            glib::ControlFlow::Continue
        });
        let weak = Rc::downgrade(self);
        let retry_job = copying.then(|| job.clone());
        glib::spawn_future_local(async move {
            let worker = Arc::clone(&progress);
            let mut result = gio::spawn_blocking(move || run_all(job, items, &worker)).await;
            let Some(state) = weak.upgrade() else {
                return;
            };
            timer.remove();
            if durable {
                let store = state.queue_store.as_ref().expect("durable copy store");
                let journal = progress.recovery.as_ref().expect("durable copy journal");
                match &mut result {
                    Ok(report) if report.journal_error.is_none() => {
                        // This report is final, even if the user cancelled its tail.
                        store.settle_prefix(count);
                        let finished = store
                            .clear_active(&state.copy_queue.borrow())
                            .and_then(|()| journal.finish());
                        if let Err(error) = finished {
                            report.journal_error = Some(error.to_string());
                            if store.has_active() {
                                state.set_pause(true);
                            }
                        }
                    }
                    incomplete => {
                        if incomplete.is_ok() {
                            // No side effect occurred for the item whose checkpoint
                            // failed. A rename may already have made it visible on disk.
                            store.settle_prefix(journal.checked());
                        }
                        let restored = store
                            .restore_active(&mut state.copy_queue.borrow_mut())
                            .and_then(|()| {
                                if incomplete.is_ok() {
                                    journal.finish()
                                } else {
                                    Ok(())
                                }
                            });
                        state.set_pause(true);
                        if let Err(error) = restored {
                            state.show_error(
                                "Не удалось восстановить очередь",
                                &error.to_string(),
                                true,
                            );
                        }
                    }
                }
            }
            state.cancel.disconnect(cancel_handler);
            state.cancel.set_visible(false);
            state.progress.set_visible(false);
            state.current_copy.set_visible(false);
            state.file_progress.set_visible(false);
            state.busy.set(false);
            state.copying.set(false);
            state.active_copy.borrow_mut().take();
            if !state.has_waiting_copy() {
                state.set_pause(false);
            }
            state.update_buttons();
            state.refresh_recovery();
            match result {
                Ok(report) => {
                    let failed = report.failures.len();
                    let mut text = if report.cancelled {
                        format!(
                            "Отменено. Завершено: {}. Ошибок: {}. Пропущено: {}.",
                            report.done, failed, report.skipped
                        )
                    } else if failed == 0 && report.skipped == 0 {
                        format!("Готово. Обработано объектов: {}.", report.done)
                    } else {
                        format!(
                            "Завершено: {}. Ошибок: {}. Пропущено: {}.",
                            report.done, failed, report.skipped
                        )
                    };
                    if report.journal_error.is_some() {
                        text.push_str(" Не удалось сохранить журнал операций.");
                    }
                    state.set_status(&text);
                    {
                        let time = glib::DateTime::now_local()
                            .and_then(|time| time.format("%H:%M:%S"))
                            .unwrap_or_default();
                        let mut errors = report
                            .failures
                            .iter()
                            .take(5)
                            .map(|failure| failure.message.as_str())
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        if let Some(error) = &report.journal_error {
                            if !errors.is_empty() {
                                errors.push_str("\n\n");
                            }
                            errors.push_str(&format!("Журнал операций: {error}"));
                        }
                        let mut description = format!("{time} {operation}\n{text}\n{files}");
                        if (retry_job.is_none() || report.journal_error.is_some())
                            && !errors.is_empty()
                        {
                            description.push('\n');
                            description.push_str(&errors);
                        }
                        if failed > 0 || report.journal_error.is_some() {
                            let mut detail = errors;
                            if failed > 5 {
                                detail.push_str("\n\nПоказаны первые пять ошибок.");
                            }
                            state.show_error(&text, &detail, !copying);
                        }
                        let retries = if let Some(job) = retry_job {
                            let target = job.copy_destination().expect("copy job");
                            report
                                .failures
                                .into_iter()
                                .map(
                                    |Failure {
                                         item,
                                         message,
                                         partial,
                                     }| {
                                        let label = format!("{} → {target}", item.0.label());
                                        let mut job = job.clone();
                                        if let Job::NetworkCopy { resume, .. } = &mut job {
                                            *resume = partial
                                                .map(|partial| Arc::new(Mutex::new(Some(partial))));
                                        }
                                        (
                                            message,
                                            RefCell::new(Some(QueuedCopy {
                                                items: vec![item],
                                                job,
                                                label,
                                            })),
                                        )
                                    },
                                )
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let mut history = state.job_history.borrow_mut();
                        history.push_front(Rc::new(JobHistory {
                            description,
                            retries,
                        }));
                        history.truncate(20);
                    }
                }
                Err(_) => {
                    state.set_status("Фоновая операция прервалась. Проверьте содержимое панелей.");
                    state.show_error(
                        "Операция прервалась",
                        "Проверьте исходный каталог и каталог назначения.",
                        !copying,
                    );
                }
            }
            state.update_queue();
            if !state.start_next_copy() {
                state.copy_policy.lock().unwrap().take();
                for (i, pane) in state.panes.iter().enumerate() {
                    if !pane.loading.get() {
                        let location = pane.location.borrow().clone();
                        if let Some(location) = location.filter(|location| {
                            location.local_path().is_some()
                                || (remote_changed && location.is_transfer_remote())
                        }) {
                            state.load(i, location);
                        }
                    }
                }
            }
        });
    }

    fn confirm_copy_conflict(
        &self,
        conflict: files::CopyConflict,
        sender: std::sync::mpsc::SyncSender<files::CopyChoice>,
    ) {
        use files::CopyChoice;
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&window)
            .modal(true)
            .title("Конфликт копирования")
            .text("Объект с таким именем уже существует")
            .secondary_text(path_label(&conflict.destination))
            .build();
        let all = gtk::CheckButton::with_label("Применить к остальным конфликтам очереди");
        all.set_visible(conflict.remember);
        all.set_margin_start(16);
        all.set_margin_end(16);
        all.set_margin_bottom(12);
        dialog.content_area().append(&all);
        dialog.add_button("Отменить задание", gtk::ResponseType::Cancel);
        dialog.add_button("Пропустить", gtk::ResponseType::Reject);
        dialog.add_button("Сохранить обе копии", gtk::ResponseType::Accept);
        if conflict.can_replace {
            dialog
                .add_button("Заменить", gtk::ResponseType::Other(1))
                .add_css_class("destructive-action");
        }
        dialog.set_default_response(gtk::ResponseType::Reject);
        let policy = Arc::clone(&self.copy_policy);
        dialog.connect_response(move |dialog, response| {
            let choice = match response {
                gtk::ResponseType::Reject => CopyChoice::Skip,
                gtk::ResponseType::Accept => CopyChoice::KeepBoth,
                gtk::ResponseType::Other(1) => CopyChoice::Replace,
                _ => CopyChoice::Cancel,
            };
            if conflict.remember && all.is_active() && !matches!(choice, CopyChoice::Cancel) {
                policy.lock().unwrap().replace(choice);
            }
            let _ = sender.try_send(choice);
            dialog.close();
        });
        dialog.present();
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
