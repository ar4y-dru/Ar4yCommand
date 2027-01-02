use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fs, io,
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
    locations::{self, Kind, Location, RemoteUri},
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
mod jobs;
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
mod shell;
mod shortcuts;
mod system_actions;
mod terminal;
mod viewer;
mod wfx_panel;
mod workspaces;

use network_copy::accepts_network_copy;

const NAV_HINT: &str = "Tab — сменить панель    ·    Ctrl+L — ввести путь";

use jobs::{
    Failure, FileProgress, Job, JobHistory, JobItem, JobProgress, QueuedCopy, Report, run_all,
};
pub use shell::build;
use shell::style_menu;

pub(crate) fn clear_box(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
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
    actions: Vec<(Action, gtk::Button)>,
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
    viewer: viewer::Panel,
    operation_history: RefCell<crate::file_commands::OperationHistory>,
    directory_watches: [RefCell<Option<live_panels::Watch>>; 2],
    reveal: [RefCell<Option<PathBuf>>; 2],
    wfx: crate::wfx::Pool,
    loading_wfx: [Cell<bool>; 2],
    home: PathBuf,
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
    wfx: crate::wfx::Pool,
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
        Location::Wfx(location) => {
            let client = wfx_panel::client(&wfx, window);
            let _cancel = wfx_panel::CancelOnDrop(client.cancelled.clone());
            gio::spawn_blocking(move || client.scan(location, hidden))
                .await
                .map_err(|_| crate::tr!("Сбой фонового чтения каталога.").to_owned())?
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
        for &(action, ref button) in &self.actions {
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
        if self.viewer.visible() {
            return viewer::key(self, key, modifiers);
        }
        // Capture runs before VTE. Let the shell handle Tab, Ctrl+R and function keys.
        if self.terminal.has_focus() {
            return glib::Propagation::Proceed;
        }
        let relevant = modifiers
            & (M::CONTROL_MASK | M::SHIFT_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK);
        let i = self.active.get();
        if key == K::Escape && relevant.is_empty() {
            if workspaces::cancel_restore(self) {
                return glib::Propagation::Stop;
            }
            if self.loading_wfx[i].get() {
                self.invalidate_load(i);
                self.set_loading(i, false);
                let pane = &self.panes[i];
                if let Some(location) = pane.location.borrow().as_ref() {
                    pane.address.set_text(&location.label());
                }
                pane.update_info();
                self.update_buttons();
                self.set_status(crate::tr!("Операция прервана."));
                return glib::Propagation::Stop;
            }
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
            if matches!(command, file_menu::Command::Undo | file_menu::Command::Redo)
                && !self.panes[i].file_list_has_focus()
            {
                // Leave editor undo and redo shortcuts to address and filter fields when typing.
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
            (K::Tab, mask) if mask.is_empty() && self.panes[i].file_list_has_focus() => {
                self.focus_pane(1 - i);
            }
            (K::l | K::L, M::CONTROL_MASK) => {
                self.panes[i].address.grab_focus();
                self.panes[i].address.select_region(0, -1);
            }
            (K::r | K::R, M::CONTROL_MASK) => self.refresh(),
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
        self.active.replace(i);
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

    fn toggle_hidden(&self) {
        self.hidden.set_active(!self.hidden.is_active());
    }

    fn action_enabled(&self, action: Action) -> bool {
        self.actions
            .iter()
            .any(|(candidate, button)| *candidate == action && button.is_sensitive())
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
        let rows = panel.selected_rows();
        let has_selection = !rows.is_empty();
        let wfx_selection = std::cell::LazyCell::new(|| {
            wfx_panel::Selection::from_kinds(panel.selected_kinds(&rows))
        });
        let selected = ready && has_selection;
        let transfer = selected && !peer.loading.get() && local(&other) && *current != *other;
        let file = !panel.loading.get() && panel.document_target().is_some();
        let archive = !panel.loading.get() && matches!(*current, Some(Location::Archive(..)));
        let remote =
            !panel.loading.get() && current.as_ref().is_some_and(Location::is_transfer_remote);
        let remote_selection = remote && has_selection;
        for (action, button) in &self.actions {
            if *action == Action::Trash {
                shortcuts::update_delete_button(
                    self,
                    button,
                    matches!(*current, Some(Location::Wfx(_))),
                );
            }
            if wfx_panel::handles(current.as_ref(), other.as_ref(), *action) {
                button.set_sensitive(wfx_panel::enabled(self, *action, *wfx_selection));
                continue;
            }
            button.set_sensitive(match action {
                Action::View => file || archive && panel.document_entry().is_some(),
                Action::Edit => idle && file,
                Action::Copy => {
                    transfer
                        || can_navigate
                            && archive
                            && !peer.loading.get()
                            && local(&other)
                            && has_selection
                        || (can_navigate
                            && !panel.loading.get()
                            && !peer.loading.get()
                            && has_selection
                            && accepts_network_copy(current.as_ref(), other.as_ref()))
                }
                Action::Move => {
                    idle && (transfer
                        || remote_selection
                            && !peer.loading.get()
                            && remote_actions::can_move(current.as_ref(), other.as_ref()))
                }
                Action::NewFolder => idle && (!panel.loading.get() && local(&current) || remote),
                Action::Trash => idle && (selected || remote_selection),
            });
        }
        for p in &self.panes {
            let has_parent = p
                .location
                .borrow()
                .as_ref()
                .is_some_and(Location::has_parent);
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
        self.loading_wfx[i].set(false);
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
        self.loading_wfx[i].set(location.wfx().is_some());
        pane.update_info();
        self.update_buttons();
        let hidden = self.hidden.is_active();
        let label = location.label();
        let weak = Rc::downgrade(self);
        let window = self.window.clone();
        let credentials = self.network_credentials.clone();
        let settings = self.preferences.settings.clone();
        let wfx = self.wfx.clone();
        let task = glib::spawn_future_local(async move {
            let linked = match &intent {
                LoadIntent::Linked(root) => Some(root.clone()),
                _ => None,
            };
            let result =
                read_location(location, hidden, window, linked, credentials, settings, wfx).await;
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
        if listing.location.wfx().is_some() {
            if listing.vanished != 0 {
                self.set_status(crate::tr!(
                    "WFX вернул неполный список. Операции с такими каталогами ограничены."
                ));
            }
        } else if listing.vanished != 0 {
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
        } else if let Some(address) = entered.strip_prefix("wfx://") {
            wfx_panel::enter(self, i, address);
            return;
        } else if let Some(uri) = RemoteUri::parse(entered) {
            Location::Remote(uri)
        } else if entered == "~" {
            Location::Local(self.home.clone())
        } else if let Some(rest) = entered.strip_prefix("~/") {
            Location::Local(self.home.join(rest.trim_start_matches('/')))
        } else if Path::new(entered).is_absolute() {
            Location::Local(PathBuf::from(entered))
        } else if let Some(at) = current.wfx().filter(|_| !entered.contains("://")) {
            let Some(folder) = at.resolve(entered) else {
                self.set_status(crate::tr!("Недопустимый путь WFX."));
                return;
            };
            Location::Wfx(folder)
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
            .and_then(|location| {
                location.parent().or_else(|| {
                    location.wfx().map(|_| {
                        preferences::wfx_return(self, i)
                            .unwrap_or_else(|| Location::Local(self.home.clone()))
                    })
                })
            });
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
                    Kind::File => viewer::open_archive(self, index, path),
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
            Location::Wfx(_) => {
                wfx_panel::activate(self, i, entry);
                return;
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
                    let message = crate::trf!(
                        "Не удалось открыть {label}: {error}",
                        label = label,
                        error = error
                    );
                    if state.viewer.visible() {
                        state.viewer.set_status(&message);
                    } else {
                        state.set_status(&message);
                    }
                }
            }
        });
    }

    fn action(self: &Rc<Self>, action: Action) {
        let i = self.active.get();
        if wfx_panel::handles(
            self.panes[i].location.borrow().as_ref(),
            self.panes[1 - i].location.borrow().as_ref(),
            action,
        ) {
            wfx_panel::start(self, action);
            return;
        }
        if matches!(action, Action::View | Action::Edit) {
            if action == Action::Edit && self.file_operations_busy() {
                return;
            }
            let panel = &self.panes[self.active.get()];
            if !panel.loading.get() {
                if action == Action::View
                    && let Some(entry) = panel.document_entry()
                {
                    viewer::open(self, entry);
                } else if let Some((path, identity)) = panel.document_target() {
                    context_menu::edit(self, path, identity);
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
