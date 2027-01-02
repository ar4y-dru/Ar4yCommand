use std::sync::mpsc;

use super::*;
use crate::{
    locations::{Entry, WfxLocation},
    plugins::{PluginType, enabled_plugins},
    wfx,
};

pub(super) struct CancelOnDrop(pub Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

// WFX callbacks are synchronous. Only the worker thread waits for the answer.
// A superseded navigation cancels its question even if it is already on screen.
pub(super) fn client(
    pool: &wfx::Pool,
    window: glib::WeakRef<gtk::ApplicationWindow>,
) -> wfx::Client {
    let parent: glib::SendWeakRef<_> = window.into();
    pool.client(move |id, prompt, cancelled| {
        let parent = parent.clone();
        let id = id.to_owned();
        let stop = cancelled.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        glib::idle_add_once(move || {
            if let Some(parent) = parent.upgrade().filter(|_| !stop.load(Ordering::Relaxed)) {
                question(&parent, &id, prompt, stop, tx);
            }
        });
        while !cancelled.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(150)) {
                Ok(reply) => return reply,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        None
    })
}

fn question(
    parent: &gtk::ApplicationWindow,
    id: &str,
    prompt: wfx::Prompt,
    cancelled: Arc<AtomicBool>,
    tx: mpsc::SyncSender<Option<String>>,
) {
    let dialog = gtk::Dialog::builder()
        .title(format!("WFX · {id}"))
        .modal(true)
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(420)
        .build();
    let content = dialog.content_area();
    content.set_spacing(10);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    // Several WFX modules send only the request type and an initial value.
    let description = if prompt.text.trim().is_empty() {
        match prompt.kind {
            1 => crate::tr!("Имя пользователя"),
            2 => crate::tr!("Пароль"),
            3 => crate::tr!("Учётная запись"),
            4 => crate::tr!("Имя пользователя прокси-сервера"),
            5 => crate::tr!("Пароль прокси-сервера"),
            6 => crate::tr!("Папка назначения"),
            7 => crate::tr!("Адрес сервера"),
            _ if prompt.title.trim().is_empty() => crate::tr!("Запрос WFX-плагина"),
            _ => "",
        }
    } else {
        &prompt.text
    };
    for (text, style) in [(prompt.title.as_str(), "heading"), (description, "body")] {
        if !text.is_empty() {
            let label = gtk::Label::builder()
                .label(text)
                .wrap(true)
                .wrap_mode(pango::WrapMode::WordChar)
                .xalign(0.0)
                .max_width_chars(58)
                .lines(12)
                .ellipsize(pango::EllipsizeMode::End)
                .build();
            label.add_css_class(style);
            content.append(&label);
        }
    }
    let input = (prompt.kind < 8).then(|| {
        let password = matches!(prompt.kind, 2 | 5);
        let entry = gtk::Entry::builder()
            .visibility(!password)
            .text(if password { "" } else { &prompt.initial })
            .activates_default(true)
            .max_length(prompt.limit.saturating_sub(1).min(32767) as i32)
            .build();
        if password {
            entry.set_input_purpose(gtk::InputPurpose::Password);
            entry.set_input_hints(gtk::InputHints::PRIVATE);
        }
        content.append(&entry);
        entry
    });
    if prompt.kind != 8 {
        dialog.add_button(
            if prompt.kind == 9 {
                crate::tr!("Нет")
            } else {
                crate::tr!("Отмена")
            },
            gtk::ResponseType::Cancel,
        );
    }
    let accept = dialog.add_button(
        if prompt.kind == 9 {
            crate::tr!("Да")
        } else {
            crate::tr!("ОК")
        },
        gtk::ResponseType::Accept,
    );
    if let Some(input) = &input {
        let fits = move |entry: &gtk::Entry| {
            let value = entry.text();
            let units = if prompt.wide {
                value.encode_utf16().count()
            } else {
                value.len()
            };
            units < prompt.limit
        };
        accept.set_sensitive(fits(input));
        input.connect_changed(move |entry| accept.set_sensitive(fits(entry)));
    }
    dialog.set_default_response(if matches!(prompt.kind, 9 | 10) {
        gtk::ResponseType::Cancel
    } else {
        gtk::ResponseType::Accept
    });
    let field = input.as_ref().map(|entry| entry.downgrade());
    dialog.connect_response(move |dialog, response| {
        let entry = field.as_ref().and_then(|entry| entry.upgrade());
        let reply = (response == gtk::ResponseType::Accept).then(|| {
            entry
                .as_ref()
                .map(|entry| entry.text().to_string())
                .unwrap_or_default()
        });
        if let Some(entry) = entry {
            entry.set_text("");
        }
        let _ = tx.try_send(reply);
        dialog.close();
    });
    let weak = dialog.downgrade();
    glib::timeout_add_local(Duration::from_millis(150), move || {
        let Some(dialog) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if cancelled.load(Ordering::Relaxed) || !parent_visible(&dialog) {
            dialog.response(gtk::ResponseType::Cancel);
            return glib::ControlFlow::Break;
        }
        glib::ControlFlow::Continue
    });
    dialog.present();
    if let Some(input) = input {
        input.grab_focus();
        input.select_region(0, -1);
    }
}

fn parent_visible(dialog: &gtk::Dialog) -> bool {
    dialog
        .transient_for()
        .is_some_and(|window| window.is_visible())
}

pub(super) fn open(state: &Rc<Commander>) {
    let Some(window) = state.window.upgrade().filter(|_| state.can_navigate()) else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!("Виртуальные файловые системы (WFX)"))
        .modal(true)
        .transient_for(&window)
        .destroy_with_parent(true)
        .default_width(480)
        .build();
    let area = dialog.content_area();
    area.set_spacing(12);
    area.set_margin_top(16);
    area.set_margin_bottom(16);
    area.set_margin_start(16);
    area.set_margin_end(16);
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.add_css_class("boxed-list");
    let plugins = match enabled_plugins(PluginType::Wfx) {
        Ok(plugins) => plugins,
        Err(message) => {
            state.show_error("WFX", &message, true);
            return;
        }
    };
    let i = state.active.get();
    if plugins.is_empty() {
        area.append(
            &gtk::Label::builder()
                .wrap(true)
                .xalign(0.0)
                .label(crate::tr!(
                    "Нет включённых WFX-плагинов. Установите или включите плагин в менеджере."
                ))
                .build(),
        );
    } else {
        for (plugin, _) in &plugins {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_top(10);
            row.set_margin_bottom(10);
            row.set_margin_start(12);
            row.set_margin_end(12);
            row.append(&gtk::Image::from_icon_name("folder-remote-symbolic"));
            let labels = gtk::Box::new(gtk::Orientation::Vertical, 2);
            labels.set_hexpand(true);
            for (text, style) in [
                (&plugin.name, "heading"),
                (&format!("wfx://{}/", plugin.id), "dim-label"),
            ] {
                let label = gtk::Label::builder()
                    .xalign(0.0)
                    .label(text)
                    .ellipsize(pango::EllipsizeMode::End)
                    .build();
                label.add_css_class(style);
                labels.append(&label);
            }
            row.append(&labels);
            row.append(&gtk::Image::from_icon_name("go-next-symbolic"));
            list.append(&row);
        }
        let weak = dialog.downgrade();
        list.connect_row_activated(move |list, row| {
            list.select_row(Some(row));
            if let Some(dialog) = weak.upgrade() {
                dialog.response(gtk::ResponseType::Accept);
            }
        });
        list.select_row(list.row_at_index(0).as_ref());
        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .propagate_natural_height(true)
            .max_content_height(420)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        area.append(&scroll);
    }
    dialog.add_button(crate::tr!("Менеджер плагинов"), gtk::ResponseType::Other(1));
    dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
    if !plugins.is_empty() {
        dialog
            .add_button(crate::tr!("Открыть"), gtk::ResponseType::Accept)
            .add_css_class("suggested-action");
        dialog.set_default_response(gtk::ResponseType::Accept);
    }
    let weak = Rc::downgrade(state);
    dialog.connect_response(move |dialog, response| {
        dialog.close();
        let Some(state) = weak.upgrade() else { return };
        match response {
            gtk::ResponseType::Other(1) => super::plugins::open(&state),
            gtk::ResponseType::Accept => {
                if let Some((plugin, _)) = list
                    .selected_row()
                    .and_then(|row| plugins.get(row.index() as usize))
                {
                    enter(&state, i, &plugin.id);
                }
            }
            _ => {}
        }
    });
    dialog.present();
}

pub(super) fn enter(state: &Rc<Commander>, i: usize, address: &str) {
    let (id, path) = address.split_once('/').unwrap_or((address, ""));
    let plugins = match enabled_plugins(PluginType::Wfx) {
        Ok(plugins) => plugins,
        Err(error) => return state.set_status(&error),
    };
    let Some((plugin, path_to_plugin)) = plugins.into_iter().find(|(plugin, _)| plugin.id == id)
    else {
        return state.set_status(crate::tr!("Плагин отключён или удалён."));
    };
    let root = WfxLocation::root(path_to_plugin, plugin.id);
    let Some(folder) =
        glib::uri_unescape_string(path, None::<&str>).and_then(|path| root.resolve(&path))
    else {
        return state.set_status(crate::tr!("Недопустимый путь WFX."));
    };
    state.set_status(crate::tr!(NAV_HINT));
    state.navigate(i, Location::Wfx(folder));
    state.focus_pane(i);
}

pub(super) fn activate(state: &Rc<Commander>, i: usize, entry: Entry) {
    if entry.kind == Kind::Directory {
        return state.navigate(i, entry.location);
    }
    let Some(location) = entry.location.wfx() else {
        return;
    };
    if !location.capabilities.execute || entry.kind == Kind::Other {
        if entry.kind == Kind::File && location.capabilities.get {
            super::viewer::open_wfx(state, entry);
        } else {
            state.set_status(crate::tr!("Плагин WFX не поддерживает эту операцию."));
        }
        return;
    }
    let request = state.invalidate_load(i);
    state.set_loading(i, true);
    state.loading_wfx[i].set(true);
    state.panes[i].update_info();
    state.update_buttons();
    let client = client(&state.wfx, state.window.clone());
    let weak = Rc::downgrade(state);
    let task = glib::spawn_future_local(async move {
        let _cancel = CancelOnDrop(client.cancelled.clone());
        let item = entry.clone();
        let result = gio::spawn_blocking(move || client.open(&item)).await;
        let Some(state) = weak
            .upgrade()
            .filter(|s| s.panes[i].request.get() == request)
        else {
            return;
        };
        state.set_loading(i, false);
        state.panes[i].update_info();
        state.update_buttons();
        if !state.can_navigate() {
            return;
        }
        match result {
            Ok(Ok(wfx::Opened::Navigate(folder))) => state.navigate(i, Location::Wfx(folder)),
            Ok(Ok(wfx::Opened::Refresh)) => state.refresh_panel(i),
            Ok(Ok(wfx::Opened::View)) if !state.viewer.visible() => {
                super::viewer::open_wfx(&state, entry)
            }
            Ok(Ok(wfx::Opened::View)) => {}
            Ok(Err(error)) => state.show_error("WFX", &error, true),
            Err(_) => state.set_status(crate::tr!("Сбой фонового открытия файла.")),
        }
    });
    *state.panes[i].pending.borrow_mut() = Some(task);
}

pub(super) fn handles(
    current: Option<&Location>,
    target: Option<&Location>,
    action: Action,
) -> bool {
    matches!(current, Some(Location::Wfx(_)))
        || matches!(action, Action::Copy | Action::Move) && matches!(target, Some(Location::Wfx(_)))
}

#[derive(Clone, Copy, Default)]
pub(super) struct Selection {
    files: bool,
    folders: bool,
}

impl Selection {
    pub(super) fn from_kinds(kinds: impl Iterator<Item = Kind>) -> Self {
        let mut selection = Self::default();
        for kind in kinds {
            match kind {
                Kind::Directory => selection.folders = true,
                Kind::File => selection.files = true,
                // An unsupported item blocks the entire selection.
                _ => return Self::default(),
            }
        }
        selection
    }

    fn can_copy_to(self, target: &WfxLocation) -> bool {
        target.capabilities.put && (!self.folders || target.capabilities.mkdir)
    }
}

pub(super) fn enabled(state: &Commander, action: Action, selection: Selection) -> bool {
    let i = state.active.get();
    let here = &state.panes[i];
    let peer = &state.panes[1 - i];
    if here.loading.get() || (action != Action::View && state.file_operations_busy()) {
        return false;
    }
    let current = here.location.borrow();
    let source = current.as_ref().and_then(Location::wfx);
    let caps = source.map(|at| at.capabilities).unwrap_or_default();
    match action {
        Action::View => return caps.get && here.document_entry().is_some(),
        Action::Edit => return false,
        Action::NewFolder => return caps.mkdir,
        _ => {}
    }
    if !selection.files && !selection.folders {
        return false;
    }
    if action == Action::Trash {
        return (!selection.files || caps.delete) && (!selection.folders || caps.rmdir);
    }
    if peer.loading.get() {
        return false;
    }
    let other = peer.location.borrow();
    match (action, current.as_ref(), other.as_ref()) {
        (Action::Copy, Some(Location::Wfx(_)), Some(Location::Local(_))) => caps.get,
        (Action::Copy, Some(local), Some(Location::Wfx(to))) if local.is_local_source() => {
            selection.can_copy_to(to)
        }
        (action, Some(Location::Wfx(from)), Some(Location::Wfx(to)))
            if from.plugin != to.plugin || from.path != to.path =>
        {
            match action {
                Action::Copy => caps.get && selection.can_copy_to(to),
                Action::Move => from.plugin == to.plugin && caps.rename,
                _ => false,
            }
        }
        _ => false,
    }
}

pub(super) fn start(state: &Rc<Commander>, action: Action) {
    let i = state.active.get();
    let here = &state.panes[i];
    let entries = match action {
        Action::Copy | Action::Move | Action::Trash => here.selected_entries(),
        _ => Vec::new(),
    };
    let selection = Selection::from_kinds(entries.iter().map(|entry| entry.kind));
    if !enabled(state, action, selection) {
        state.set_status(if action == Action::Move {
            crate::tr!("Перемещение WFX доступно между разными папками одного плагина. Для других направлений используйте копирование.")
        } else {
            crate::tr!("Проверьте выделение, папку назначения и доступные операции WFX.")
        });
        return;
    }
    if action == Action::View {
        if let Some(entry) = here.document_entry() {
            super::viewer::open_wfx(state, entry);
        }
        return;
    }
    let Some(current) = here.location.borrow().clone() else {
        return;
    };
    if action == Action::NewFolder {
        if let Location::Wfx(folder) = current {
            mkdir(state, folder);
        }
        return;
    }
    let target = state.panes[1 - i].location.borrow().clone();
    let (operation, caption) = match (action, target.as_ref()) {
        (Action::Copy, Some(Location::Local(path))) => {
            let directory = match files::DirectoryIdentity::from_path(path) {
                Ok(id) => id,
                Err(error) => return state.show_error("WFX", &error.to_string(), true),
            };
            (
                wfx::Action::Download(path.clone(), directory),
                crate::tr!("Копировать"),
            )
        }
        (Action::Copy, Some(Location::Wfx(folder))) => (
            wfx::Action::CopyTo(folder.clone()),
            crate::tr!("Копировать"),
        ),
        (Action::Move, Some(Location::Wfx(folder))) => {
            (wfx::Action::Move(folder.clone()), crate::tr!("Переместить"))
        }
        (Action::Trash, _) => (wfx::Action::Remove, crate::tr!("Удалить без корзины")),
        _ => return,
    };
    let summary = if entries.len() == 1 {
        entries[0].location.label()
    } else {
        crate::trf!("Объектов: {}", entries.len()) + "\n" + &current.label()
    };
    let detail = if action == Action::Trash {
        crate::trf!(
            "{}\n\nФайлы и пустые папки будут удалены безвозвратно. Отменить удаление через WFX нельзя.",
            summary
        )
    } else {
        crate::trf!(
            "{}\n→ {}\n\nСуществующие файлы не заменяются.",
            summary,
            target.unwrap().label()
        )
    };
    let weak = Rc::downgrade(state);
    state.confirm(
        &format!("WFX · {caption}"),
        &detail,
        caption,
        action == Action::Trash,
        false,
        move || {
            if let Some(state) = weak.upgrade() {
                submit(&state, operation.clone(), entries.clone());
            }
        },
    );
}

fn submit(state: &Rc<Commander>, action: wfx::Action, entries: Vec<Entry>) {
    let items = entries
        .iter()
        .map(|entry| (entry.location.clone(), entry.identity))
        .collect();
    let selected = entries
        .into_iter()
        .filter_map(|entry| {
            let location = entry.location.wfx()?.clone();
            Some((location, entry))
        })
        .collect();
    let client = client(&state.wfx, state.window.clone());
    state.start_job(
        Job::Wfx(Arc::new(wfx::Job {
            client,
            action,
            selected,
        })),
        items,
    );
}

fn mkdir(state: &Rc<Commander>, folder: WfxLocation) {
    file_menu::input_prompt(
        state,
        crate::tr!("Новая папка"),
        crate::tr!("Имя папки"),
        "",
        move |state, _, name| {
            let Some(folder) = folder.child(&name) else {
                return state.show_error(
                    "WFX",
                    crate::tr!("Укажите допустимое имя файла или папки."),
                    true,
                );
            };
            let job = wfx::Job {
                client: client(&state.wfx, state.window.clone()),
                action: wfx::Action::Mkdir,
                selected: Default::default(),
            };
            state.start_job(Job::Wfx(Arc::new(job)), vec![(Location::Wfx(folder), None)]);
        },
    );
}

pub(super) fn rename(state: &Rc<Commander>, i: usize, cursor: bool) {
    let pane = &state.panes[i];
    let selected = if cursor {
        pane.cursor_index()
            .and_then(|row| pane.item(row))
            .map(|entry| vec![entry])
    } else {
        None
    }
    .unwrap_or_else(|| pane.selected_entries());
    let [entry] = selected.as_slice() else {
        return state.set_status(crate::tr!("Для переименования выберите один объект."));
    };
    let Some(location) = entry
        .location
        .wfx()
        .filter(|at| at.capabilities.rename && matches!(entry.kind, Kind::File | Kind::Directory))
    else {
        return state.set_status(crate::tr!("Плагин WFX не поддерживает эту операцию."));
    };
    let original = location.path.rsplit('/').next().unwrap_or("").to_owned();
    file_menu::input_prompt(
        state,
        crate::tr!("Переименовать"),
        crate::tr!("Новое имя"),
        &original,
        move |state, _, name| {
            if !wfx::valid_name(&name) {
                return state.show_error(
                    "WFX",
                    crate::tr!("Укажите допустимое имя файла или папки."),
                    true,
                );
            }
            submit(state, wfx::Action::Rename(name), selected.clone());
        },
    );
}
