use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use gtk::{gdk, gio, glib, pango, prelude::*};

use crate::{
    files,
    locations::{self, Kind, Location, Place, RemoteUri},
    panel::Panel,
};

mod compare_dirs;
mod context_menu;
mod diagnostics;
mod file_menu;
mod network_copy;
mod network_favorites;
mod preferences;
mod search_dialog;
mod shortcuts;
mod system_actions;

use network_copy::accepts_network_copy;

const NAV_HINT: &str = "Tab — сменить панель    ·    Ctrl+L — ввести путь";

#[derive(Clone)]
enum Job {
    Copy {
        target: PathBuf,
        directory: files::DirectoryIdentity,
    },
    NetworkCopy {
        target: Location,
        directory: Option<files::DirectoryIdentity>,
    },
    Move {
        target: PathBuf,
    },
    Trash,
    NewFolder {
        parent: PathBuf,
        name: String,
    },
}

impl Job {
    fn copy_destination(&self) -> Option<String> {
        match self {
            Self::Copy { target, .. } => Some(path_label(target)),
            Self::NetworkCopy { target, .. } => Some(target.label()),
            _ => None,
        }
    }

    fn run(
        &self,
        source: &Location,
        identity: Option<files::FileIdentity>,
        progress: &JobProgress,
    ) -> Result<bool, String> {
        if let Self::NetworkCopy { target, directory } = self {
            return network_copy::copy(source, identity, target, *directory, progress);
        }
        let path = source
            .local_path()
            .ok_or("Операция доступна только для локальных файлов.")?;
        if let Some(identity) = identity {
            identity.verify(path).map_err(|error| error.to_string())?;
        }
        match self {
            Self::Copy { target, directory } => {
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
                files::copy_with_conflicts(
                    path,
                    target,
                    *directory,
                    &mut Some(&mut update),
                    &|| progress.cancelled.load(Ordering::Relaxed),
                    &mut |conflict| progress.resolve_conflict(conflict),
                )
                .map_err(|error| error.to_string())
            }
            Self::Move { target } => {
                let identity = identity.expect("move requires a selected file");
                files::move_selected(path, target, identity).map(|()| true)
            }
            Self::Trash => files::trash(path).map(|()| true).map_err(|e| e.to_string()),
            Self::NewFolder { parent, name } => files::make_dir(parent, name)
                .map(|()| true)
                .map_err(|e| e.to_string()),
            Self::NetworkCopy { .. } => unreachable!(),
        }
    }
}

struct Report {
    done: usize,
    failures: Vec<(JobItem, String)>,
    skipped: usize,
    cancelled: bool,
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
    cancellable: gio::Cancellable,
    finished: AtomicUsize,
    staged_files: AtomicUsize,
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
    fn resolve_conflict(&self, conflict: files::CopyConflict) -> files::CopyChoice {
        use files::CopyChoice;
        if let Some(choice) = *self.policy.lock().unwrap() {
            if !matches!(choice, CopyChoice::Replace) || conflict.can_replace {
                return choice;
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
            self.cancelled.store(true, Ordering::Relaxed);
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
    };
    for (path, identity) in items {
        if progress.cancelled.load(Ordering::Relaxed) {
            result.skipped = total - result.done - result.failures.len();
            result.cancelled = true;
            break;
        }
        *progress.file.lock().unwrap() = None;
        progress.staged_files.store(0, Ordering::Relaxed);
        match job.run(&path, identity, progress) {
            Ok(true) => result.done += 1,
            Ok(false) => result.skipped += 1,
            Err(_) if progress.cancelled.load(Ordering::Relaxed) => {
                result.skipped = total - result.done - result.failures.len();
                result.cancelled = true;
                break;
            }
            Err(error) => {
                let message = format!("{}: {error}", path.label());
                result.failures.push(((path, identity), message));
            }
        }
        progress.finished.store(
            result.done + result.failures.len() + result.skipped,
            Ordering::Relaxed,
        );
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
    cancel: gtk::Button,
    active: Cell<usize>,
    hidden: gtk::ToggleButton,
    refresh: gtk::Button,
    busy: Cell<bool>,
    copying: Cell<bool>,
    copy_queue: RefCell<VecDeque<QueuedCopy>>,
    copy_policy: Arc<Mutex<Option<files::CopyChoice>>>,
    job_history: RefCell<VecDeque<Rc<JobHistory>>>,
    preferences: preferences::Preferences,
    system_actions: system_actions::SystemActions,
    clipboard_transfer: RefCell<Option<context_menu::Transfer>>,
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
    content.append(&split);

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
    let bindings = RefCell::new(shortcuts::load(&preferences.settings));
    preferences.restore_layout(&window, &panes);
    window.set_child(Some(&content));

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
        cancel,
        active: Cell::new(0),
        hidden,
        refresh,
        busy: Cell::new(false),
        copying: Cell::new(false),
        copy_queue: RefCell::new(VecDeque::new()),
        copy_policy: Default::default(),
        job_history: RefCell::new(VecDeque::new()),
        preferences,
        system_actions: Default::default(),
        clipboard_transfer: RefCell::new(None),
        reveal: Default::default(),
        home,
    });
    for button in [
        file_menu::build(&state, &window),
        preferences::menu(&state, &window),
    ] {
        style_menu(&button);
        header.pack_start(&button);
    }
    content.prepend(&system_actions::menu(&state, &window));
    state.connect(&window);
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

impl Commander {
    fn connect(self: &Rc<Self>, window: &gtk::ApplicationWindow) {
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
                state.preferences.save_session(&state, window);
                glib::Propagation::Proceed
            }
        });
        for (i, pane) in self.panes.iter().enumerate() {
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
            (K::h | K::H, M::CONTROL_MASK)
                if self.can_navigate() && self.panes.iter().all(|pane| !pane.loading.get()) =>
            {
                self.hidden.set_active(!self.hidden.is_active())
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

    fn set_active(&self, i: usize) {
        self.active.set(i);
        for (index, panel) in self.panes.iter().enumerate() {
            panel.set_active(i == index);
        }
        self.update_buttons();
    }

    fn focus_pane(&self, i: usize) {
        self.set_active(i);
        self.panes[i].view.grab_focus();
    }

    fn set_status(&self, text: &str) {
        self.status.set_text(text);
        self.status.set_tooltip_text(Some(text));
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
        let ready = can_navigate && !panel.loading.get() && local(&current);
        let selected = ready && !panel.selection.selection().is_empty();
        let transfer = selected && !peer.loading.get() && local(&other) && *current != *other;
        let file = !panel.loading.get() && panel.document_target().is_some();
        for (button, enabled) in self.actions.iter().zip([
            file,
            idle && file,
            transfer
                || (can_navigate
                    && !panel.loading.get()
                    && !peer.loading.get()
                    && !panel.selection.selection().is_empty()
                    && accepts_network_copy(current.as_ref(), other.as_ref())),
            idle && transfer,
            idle && ready,
            idle && selected,
        ]) {
            button.set_sensitive(enabled);
        }
        for p in &self.panes {
            let has_parent = match p.location.borrow().as_ref() {
                Some(Location::Local(path)) => path.parent().is_some(),
                Some(Location::Remote(_)) => !p
                    .location
                    .borrow()
                    .as_ref()
                    .is_some_and(Location::is_network_root),
                None => false,
            };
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
    }

    fn can_navigate(&self) -> bool {
        !self.busy.get() || self.copying.get()
    }

    fn open_place(self: &Rc<Self>, index: usize) {
        if !self.can_navigate() {
            return;
        }
        let i = self.active.get();
        self.set_status(NAV_HINT);
        self.load(i, self.destinations[index].clone());
        self.focus_pane(i);
    }

    fn load(self: &Rc<Self>, i: usize, location: Location) {
        if !self.can_navigate() {
            return;
        }
        let pane = &self.panes[i];
        if let Some(task) = pane.pending.borrow_mut().take() {
            task.abort();
        }
        let request = pane.request.get().wrapping_add(1);
        pane.request.set(request);
        pane.loading.set(true);
        pane.update_info();
        self.update_buttons();
        let hidden = self.hidden.is_active();
        let label = location.label();
        let weak = Rc::downgrade(self);
        let window = self.window.clone();
        let task = glib::spawn_future_local(async move {
            let result = match location {
                Location::Local(path) => {
                    match gio::spawn_blocking(move || files::scan(&path, hidden)).await {
                        Ok(result) => result.map_err(|error| error.to_string()),
                        Err(_) => Err("Сбой фонового чтения каталога.".into()),
                    }
                }
                Location::Remote(uri) => locations::scan_remote(uri, hidden, window).await.map_err(
                    |error| {
                        if error.matches(gio::IOErrorEnum::NotSupported) {
                            "Сетевой протокол недоступен. Проверьте, что установлены модули GVfs."
                                .into()
                        } else {
                            error.to_string()
                        }
                    },
                ),
            };
            let Some(state) = weak.upgrade() else {
                return;
            };
            let pane = &state.panes[i];
            if pane.request.get() != request {
                return;
            }
            pane.loading.set(false);
            match result {
                Ok(listing) => {
                    if listing.vanished != 0 {
                        state.set_status("Во время чтения каталог изменился. Ctrl+R — обновить.");
                    }
                    pane.set_listing(listing);
                    if let Some(path) = state.reveal[i].borrow_mut().take() {
                        pane.select_path(&path);
                    }
                    preferences::location_changed(&state, i);
                }
                Err(error) => {
                    state.reveal[i].borrow_mut().take();
                    state.set_status(&format!(
                        "{}: не удалось открыть {label}: {error}",
                        pane.name
                    ));
                    if let Some(current) = pane.location.borrow().as_ref() {
                        pane.address.set_text(&current.label());
                    }
                }
            }
            pane.update_info();
            state.update_buttons();
        });
        *pane.pending.borrow_mut() = Some(task);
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
                            state.load(i, Location::Local(path));
                        }
                        state.focus_pane(i);
                    }
                });
                return;
            }
        }
        self.load(i, dest);
        self.focus_pane(i);
    }

    fn go_up(self: &Rc<Self>, i: usize) {
        let parent = self.panes[i]
            .location
            .borrow()
            .as_ref()
            .and_then(Location::parent);
        if let Some(parent) = parent {
            self.load(i, parent);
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
            Location::Remote(uri) => {
                match entry.kind {
                    Kind::Directory | Kind::Network => self.load(i, Location::Remote(uri)),
                    Kind::File => self.launch_file(uri.file(), Location::Remote(uri).label()),
                    _ => self.set_status("Этот сетевой объект нельзя открыть."),
                }
                return;
            }
            Location::Local(path) => path,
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
                Ok(Ok(metadata)) if metadata.is_dir() => state.load(i, Location::Local(path)),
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
            let peer = &self.panes[1 - i];
            let target = peer.location.borrow().clone();
            if accepts_network_copy(current.as_ref(), target.as_ref()) && !peer.loading.get() {
                self.confirm_network_copy(here, current.unwrap(), target.unwrap());
                return;
            }
        }
        let Some(parent) = here.local_dir() else {
            self.set_status("Файловые операции доступны только в локальных каталогах.");
            return;
        };
        if matches!(action, Action::NewFolder) {
            self.new_folder(parent);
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
                if parent == target {
                    self.set_status("Откройте другой каталог в соседней панели.");
                    return;
                }
                let mut details = format!("Куда: {}", path_label(&target));
                if matches!(action, Action::Copy) {
                    details.push_str("\nПри совпадении имён появится выбор действия.");
                    let directory = match files::DirectoryIdentity::from_path(&target) {
                        Ok(directory) => directory,
                        Err(error) => {
                            self.set_status(&error.to_string());
                            return;
                        }
                    };
                    (
                        Job::Copy { target, directory },
                        "Копировать",
                        details,
                        "Копировать",
                    )
                } else {
                    details.push_str("\nСуществующие файлы не будут заменены.");
                    details.push_str("\nЕсли обычное перемещение файла недоступно, программа попробует скопировать его и отправить оригинал в корзину.");
                    (Job::Move { target }, "Переместить", details, "Переместить")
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
        let detail = format!("Откуда: {}\n{details}", path_label(&parent));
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
        self.copy_queue.borrow_mut().push_back(copy);
        self.update_queue();
        self.start_next_copy();
    }

    fn update_queue(self: &Rc<Self>) {
        while let Some(row) = self.queue_rows.first_child() {
            self.queue_rows.remove(&row);
        }
        let queue = self.copy_queue.borrow();
        let history = self.job_history.borrow();
        self.queue_button
            .set_visible(!queue.is_empty() || !history.is_empty());
        self.queue_button.set_label(&if queue.is_empty() {
            "Журнал операций".into()
        } else {
            format!("В очереди: {}", queue.len())
        });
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
                    state.copy_queue.borrow_mut().remove(index);
                    state.update_queue();
                }
            });
            row.append(&remove);
            self.queue_rows.append(&row);
        }
        if !history.is_empty() {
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
                let retry = gtk::Button::with_label("Повторить");
                retry.set_valign(gtk::Align::Center);
                retry.set_sensitive(task.borrow().is_some());
                let entry = Rc::clone(entry);
                let state = Rc::downgrade(self);
                let window = dialog.downgrade();
                retry.connect_clicked(move |_| {
                    if let Some(state) = state.upgrade() {
                        if let Some(task) = entry.retries[index].1.take() {
                            if let Some(window) = window.upgrade() {
                                window.close();
                            }
                            state.push_copy(task);
                        }
                    }
                });
                row.append(&label);
                row.append(&retry);
                rows.append(&row);
            }
            rows.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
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
        if self.busy.get() {
            return false;
        }
        let next = self.copy_queue.borrow_mut().pop_front();
        self.update_queue();
        if let Some(copy) = next {
            self.start_job(copy.job, copy.items);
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
        if self.busy.replace(true) {
            return;
        }
        let copying = job.copy_destination().is_some();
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
            Job::Move { target } => format!("Перемещение в {}", path_label(target)),
            Job::Trash => "В корзину".into(),
            Job::NewFolder { .. } => "Создание папки".into(),
        };
        self.set_status(&format!("Выполняю операцию, объектов: {count}…"));
        self.update_buttons();
        let progress = Arc::new(JobProgress {
            policy: Arc::clone(&self.copy_policy),
            ..JobProgress::default()
        });
        self.progress.set_fraction(0.0);
        self.progress
            .set_text(Some(&format!("Задание: 0 / {count} объектов")));
        self.progress.set_visible(true);
        self.current_copy.set_text("Подготовка копирования…");
        self.current_copy.set_visible(copying);
        self.file_progress.set_fraction(0.0);
        self.file_progress.set_text(Some("Текущий файл: 0%"));
        self.file_progress.set_visible(copying);
        self.cancel.set_sensitive(true);
        self.cancel.set_visible(true);
        let cancellation = progress.clone();
        let weak = Rc::downgrade(self);
        let cancel_handler = self.cancel.connect_clicked(move |button| {
            cancellation.cancelled.store(true, Ordering::Relaxed);
            cancellation.cancellable.cancel();
            button.set_sensitive(false);
            if let Some(state) = weak.upgrade() {
                state.set_status(if copying {
                    "Останавливаю копирование…"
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
            let result = gio::spawn_blocking(move || run_all(job, items, &progress)).await;
            let Some(state) = weak.upgrade() else {
                return;
            };
            timer.remove();
            state.cancel.disconnect(cancel_handler);
            state.cancel.set_visible(false);
            state.progress.set_visible(false);
            state.current_copy.set_visible(false);
            state.file_progress.set_visible(false);
            state.busy.set(false);
            state.copying.set(false);
            state.update_buttons();
            match result {
                Ok(report) => {
                    let failed = report.failures.len();
                    let text = if report.cancelled {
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
                    state.set_status(&text);
                    {
                        let time = glib::DateTime::now_local()
                            .and_then(|time| time.format("%H:%M:%S"))
                            .unwrap_or_default();
                        let errors = report
                            .failures
                            .iter()
                            .take(5)
                            .map(|(_, error)| error.as_str())
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        let mut description = format!("{time} {operation}\n{text}\n{files}");
                        if retry_job.is_none() && !errors.is_empty() {
                            description.push('\n');
                            description.push_str(&errors);
                        }
                        if failed > 0 {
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
                                .map(|(item, error)| {
                                    let label = format!("{} → {target}", item.0.label());
                                    (
                                        error,
                                        RefCell::new(Some(QueuedCopy {
                                            items: vec![item],
                                            job: job.clone(),
                                            label,
                                        })),
                                    )
                                })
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
                                || (copying && location.is_transfer_remote())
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
            if all.is_active() && !matches!(choice, CopyChoice::Cancel) {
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
