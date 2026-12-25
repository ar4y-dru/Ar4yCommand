use std::{
    cell::Cell,
    io::Read,
    path::{Path, PathBuf},
    rc::Rc,
};

use gtk::{gdk, gdk_pixbuf, gio, glib, graphene, prelude::*};

use super::{Action, Commander, Job, file_menu, file_shelf, path_label, preferences};
use crate::{
    file_commands::{self, Selected},
    files,
    locations::{Entry, Kind, Location},
    settings::OptionId,
};

const URIS: &str = "text/uri-list";
const GNOME: &str = "x-special/gnome-copied-files";
const CLIPBOARD_LIMIT: usize = 1024 * 1024;
const FILE_LIMIT: usize = 1024;

pub(super) fn drop_target(state: &Rc<Commander>, i: usize) {
    let formats = gdk::ContentFormats::new(&[URIS]);
    let drop = gtk::DropTargetAsync::new(Some(formats), gdk::DragAction::COPY);
    let weak = Rc::downgrade(state);
    drop.connect_drop(move |_, drop, _, _| {
        let Some(state) = weak.upgrade() else {
            return false;
        };
        let pane = &state.panes[i];
        let Some(target) = pane
            .local_dir()
            .filter(|_| !pane.loading.get() && state.can_navigate())
        else {
            return false;
        };
        let Ok(directory) = files::DirectoryIdentity::from_path(&target) else {
            return false;
        };
        let drop = drop.clone();
        let weak = Rc::downgrade(&state);
        glib::spawn_future_local(async move {
            let result = async {
                let (stream, _) = drop
                    .read_future(&[URIS], glib::Priority::DEFAULT)
                    .await
                    .map_err(|error| error.to_string())?;
                let (mut paths, _) = parse_clipboard(&read_file_list(&stream).await?, false)?;
                paths.retain(|path| path.parent() != Some(target.as_path()));
                if paths.is_empty() {
                    return Err(crate::tr!("Файлы уже находятся в этой папке.").into());
                }
                identities(paths).await
            }
            .await;
            let Some(state) = weak.upgrade() else {
                drop.finish(gdk::DragAction::empty());
                return;
            };
            match result {
                Ok(items) if state.can_navigate() && directory.verify(&target).is_ok() => {
                    drop.finish(gdk::DragAction::COPY);
                    state.set_active(i);
                    submit_paste(&state, target, items, false, crate::tr!("Перетаскивание"));
                }
                result => {
                    drop.finish(gdk::DragAction::empty());
                    state.set_status(
                        &result
                            .err()
                            .unwrap_or_else(|| crate::tr!("Папка назначения недоступна.").into()),
                    );
                }
            }
        });
        true
    });
    state.panes[i].view.add_controller(drop);
}

pub(super) struct Transfer {
    provider: gdk::ContentProvider,
    items: Vec<Selected>,
    cut: bool,
}

struct Menu {
    actions: gio::SimpleActionGroup,
    next: usize,
}

impl Menu {
    fn add(
        &mut self,
        menu: &gio::Menu,
        label: &str,
        icon: Option<&str>,
        action: impl Fn() + 'static,
    ) {
        let name = format!("item-{}", self.next);
        self.next += 1;
        let handler = gio::SimpleAction::new(&name, None);
        handler.connect_activate(move |_, _| action());
        self.actions.add_action(&handler);
        let item = gio::MenuItem::new(Some(label), Some(&format!("context.{name}")));
        if let Some(icon) = icon {
            item.set_icon(&gio::ThemedIcon::new(icon));
        }
        menu.append_item(&item);
    }

    fn with_state(
        &mut self,
        menu: &gio::Menu,
        label: &str,
        icon: Option<&str>,
        state: &Rc<Commander>,
        action: impl Fn(&Rc<Commander>) + 'static,
    ) {
        let weak = Rc::downgrade(state);
        self.add(menu, label, icon, move || {
            if let Some(state) = weak.upgrade() {
                action(&state);
            }
        });
    }
}

pub(super) fn show_at_pointer(state: &Rc<Commander>, row: Option<u32>, point: graphene::Point) {
    let anchor = gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1);
    show(state, row, anchor, false);
}

pub(super) fn show_for_selection(state: &Rc<Commander>, single: bool) {
    let i = state.active.get();
    let pane = &state.panes[i];
    if pane.loading.get() {
        return;
    }
    let selected = pane.selected_rows();
    let first = (!selected.is_empty()).then(|| selected.minimum());
    let cursor = pane.cursor_index().filter(|&row| pane.item(row).is_some());
    let row = if single {
        cursor.or(first)
    } else {
        cursor
            .filter(|&row| selected.contains(row))
            .or(first)
            .or(cursor)
    };
    let Some(row) = row else {
        show(state, None, pane.list_menu_anchor(), single);
        return;
    };
    if let Some(anchor) = pane.row_menu_anchor(row) {
        show(state, Some(row), anchor, single);
        return;
    }
    let target = pane.selection.item(row);
    if target.is_none() || !pane.scroll_to_row(row) {
        show(state, Some(row), pane.list_menu_anchor(), single);
        return;
    }

    // An off-screen row is only bound/allocated after GTK lays out the new
    // viewport. Cancel if navigation or a model refresh replaced the row.
    let weak = Rc::downgrade(state);
    let was_selected = selected.contains(row);
    let frames = Cell::new(0);
    pane.view.add_tick_callback(move |_, _| {
        let Some(state) = weak.upgrade().filter(|state| state.active.get() == i) else {
            return glib::ControlFlow::Break;
        };
        let pane = &state.panes[i];
        if pane.loading.get()
            || pane.selection.item(row) != target
            || (was_selected && !pane.selection.is_selected(row))
        {
            return glib::ControlFlow::Break;
        }
        let anchor = pane.row_menu_anchor(row);
        frames.set(frames.get() + 1);
        if anchor.is_none() && frames.get() < 8 {
            return glib::ControlFlow::Continue;
        }
        show(
            &state,
            Some(row),
            anchor.unwrap_or_else(|| pane.list_menu_anchor()),
            single,
        );
        glib::ControlFlow::Break
    });
}

fn show(state: &Rc<Commander>, row: Option<u32>, anchor: gdk::Rectangle, single: bool) {
    let i = state.active.get();
    let pane = &state.panes[i];
    if pane.loading.get() {
        return;
    }
    let entry = row.and_then(|row| pane.item(row));
    let selected_entries = if entry.is_some() {
        pane.selected_entries()
    } else {
        Vec::new()
    };
    let selection: Vec<_> = selected_entries
        .iter()
        .filter(|entry| matches!(entry.kind, Kind::File | Kind::Directory))
        .filter_map(|entry| Some((entry.location.local_path()?.to_owned(), entry.identity?)))
        .collect();
    let multiple = !single && selection.len() > 1;
    let target = entry
        .as_ref()
        .and_then(|entry| entry.location.local_path())
        .map(Path::to_path_buf);
    let folder = pane.local_dir();
    let paste_here = match (&entry, &target) {
        (Some(entry), Some(path)) if entry.kind == Kind::Directory => Some(path.clone()),
        _ => folder.clone(),
    };
    let root = gio::Menu::new();
    let mut menu = Menu {
        actions: gio::SimpleActionGroup::new(),
        next: 0,
    };

    if let (Some(row), Some(entry)) = (row, &entry) {
        let open = gio::Menu::new();
        if !multiple && entry.kind != Kind::Other {
            let label = if entry.kind == Kind::Directory {
                crate::tr!("Открыть папку")
            } else {
                crate::tr!("Открыть")
            };
            menu.with_state(
                &open,
                label,
                Some("document-open-symbolic"),
                state,
                move |state| state.open_row(i, row),
            );
        }
        if !multiple && entry.kind == Kind::Directory {
            let location = entry.location.clone();
            menu.with_state(
                &open,
                crate::tr!("Открыть в новой вкладке"),
                Some("tab-new-symbolic"),
                state,
                move |state| {
                    preferences::open_in_tab(state, i, location.clone());
                },
            );
        }
        if !multiple && entry.kind == Kind::File && !matches!(entry.location, Location::Archive(..))
        {
            add_associations(&mut menu, &open, state, entry);
            if let Some(path) = target.clone() {
                let mime = content_type(&entry.location);
                if mime.starts_with("text/") || mime.starts_with("image/") {
                    menu.with_state(
                        &open,
                        crate::tr!("Быстрый просмотр"),
                        Some("document-preview-symbolic"),
                        state,
                        move |state| preview(state, path.clone(), mime.starts_with("image/"), None),
                    );
                }
            }
        }
        add_section(&root, &open);
    }

    let manage = gio::Menu::new();
    if let Some(folder) = &folder {
        if entry.is_none() && !state.file_operations_busy() {
            menu.with_state(
                &manage,
                crate::tr!("Новая папка…"),
                Some("folder-new-symbolic"),
                state,
                |state| state.action(Action::NewFolder),
            );
        }
        if let Some(path) = paste_here {
            let clip = pane.view.clipboard();
            let formats = clip.formats();
            if !state.file_operations_busy()
                && (formats.contain_mime_type(URIS) || formats.contain_mime_type(GNOME))
            {
                let title = if entry
                    .as_ref()
                    .is_some_and(|entry| entry.kind == Kind::Directory)
                {
                    crate::tr!("Вставить в папку")
                } else {
                    crate::tr!("Вставить")
                };
                menu.with_state(
                    &manage,
                    title,
                    Some("edit-paste-symbolic"),
                    state,
                    move |state| paste(state, path.clone()),
                );
            }
        }
        if entry.is_none() {
            let path = folder.clone();
            menu.with_state(
                &manage,
                crate::tr!("Открыть в системном файловом менеджере"),
                Some("system-file-manager-symbolic"),
                state,
                move |state| state.launch_file(gio::File::for_path(&path), path_label(&path)),
            );
        }
    }
    if let Some(entry) = entry.as_ref() {
        let path_label = entry.location.label();
        menu.with_state(
            &manage,
            crate::tr!("Копировать путь"),
            Some("edit-copy-symbolic"),
            state,
            move |state| {
                state.panes[i].view.clipboard().set_text(&path_label);
                state.set_status(crate::tr!("Путь скопирован."));
            },
        );
    }
    if !selection.is_empty() {
        let items: Vec<_> = if single {
            entry
                .as_ref()
                .and_then(|entry| target.clone().zip(entry.identity))
                .into_iter()
                .collect()
        } else {
            selection.clone()
        };
        for (label, icon, cut) in [
            (crate::tr!("Копировать файлы"), "edit-copy-symbolic", false),
            (crate::tr!("Вырезать файлы"), "edit-cut-symbolic", true),
        ] {
            if cut && state.file_operations_busy() {
                continue;
            }
            let items = items.clone();
            menu.with_state(&manage, label, Some(icon), state, move |state| {
                set_clipboard(state, items.clone(), cut)
            });
        }
    }
    if !single && entry.is_some() && state.actions[2].is_sensitive() {
        menu.with_state(
            &manage,
            crate::tr!("Копировать в соседнюю панель…"),
            None,
            state,
            |state| state.action(Action::Copy),
        );
    }
    let shelf_entries = if single || row.is_some_and(|row| !pane.selection.is_selected(row)) {
        entry.iter().cloned().collect()
    } else {
        selected_entries
    };
    if shelf_entries.iter().any(file_shelf::supports) {
        menu.with_state(
            &manage,
            crate::tr!("Добавить на файловую полку"),
            None,
            state,
            move |state| file_shelf::add_entries(state, &shelf_entries),
        );
    }
    add_section(&root, &manage);

    let tools = gio::Menu::new();
    if !state.file_operations_busy()
        && pane
            .location
            .borrow()
            .as_ref()
            .is_some_and(Location::is_transfer_remote)
    {
        if entry.is_none() {
            menu.with_state(
                &tools,
                crate::tr!("Новая папка…"),
                Some("folder-new-symbolic"),
                state,
                |state| state.action(Action::NewFolder),
            );
        } else {
            let count = pane.selected_entries().len();
            if count == 1 {
                add_command(
                    &mut menu,
                    &tools,
                    state,
                    crate::tr!("Переименовать…"),
                    file_menu::Command::Rename,
                );
            }
            if count > 0 {
                if state.actions[3].is_sensitive() {
                    menu.with_state(
                        &tools,
                        crate::tr!("Переместить в соседнюю панель…"),
                        None,
                        state,
                        |state| state.action(Action::Move),
                    );
                }
                menu.with_state(
                    &tools,
                    crate::tr!("В корзину…"),
                    Some("user-trash-symbolic"),
                    state,
                    |state| state.action(Action::Trash),
                );
                menu.with_state(
                    &tools,
                    crate::tr!("Удалить без корзины…"),
                    None,
                    state,
                    move |state| super::remote_actions::remove(state, i),
                );
            }
        }
    }
    if let Some(path) = target
        .as_ref()
        .filter(|_| {
            !multiple
                && entry
                    .as_ref()
                    .is_some_and(|entry| entry.kind == Kind::Directory)
        })
        .or_else(|| entry.is_none().then_some(folder.as_ref()).flatten())
    {
        let path = path.clone();
        let exists = state
            .preferences
            .settings
            .favorites()
            .any(|favorite| favorite == path);
        let label = if exists {
            crate::tr!("Убрать с центральной панели")
        } else {
            crate::tr!("Закрепить папку на центральной панели")
        };
        menu.with_state(
            &tools,
            label,
            Some("starred-symbolic"),
            state,
            move |state| favorite(state, &path, exists),
        );
    }
    if !state.file_operations_busy() && !selection.is_empty() {
        let archive = gio::Menu::new();
        if !single || selection.len() == 1 {
            add_command(
                &mut menu,
                &archive,
                state,
                crate::tr!("Упаковать…"),
                file_menu::Command::Pack,
            );
            if target.as_ref().is_some_and(|path| is_archive(path)) {
                if !multiple {
                    add_command(
                        &mut menu,
                        &archive,
                        state,
                        crate::tr!("Распаковать…"),
                        file_menu::Command::Extract,
                    );
                }
                add_command(
                    &mut menu,
                    &archive,
                    state,
                    crate::tr!("Проверить архив"),
                    file_menu::Command::Test,
                );
            }
            tools.append_submenu(Some(crate::tr!("Архив")), &archive);
            if !multiple {
                add_command(
                    &mut menu,
                    &tools,
                    state,
                    crate::tr!("Создать символическую ссылку…"),
                    file_menu::Command::Link,
                );
                if entry.as_ref().is_some_and(|entry| entry.kind == Kind::File) {
                    add_command(
                        &mut menu,
                        &tools,
                        state,
                        crate::tr!("Печать…"),
                        file_menu::Command::Print,
                    );
                }
            }
        }
        if !single && selection.len() == 2 {
            add_command(
                &mut menu,
                &tools,
                state,
                crate::tr!("Сравнить по содержимому"),
                file_menu::Command::Compare,
            );
        }
        add_command(
            &mut menu,
            &tools,
            state,
            if multiple {
                crate::tr!("Групповое переименование…")
            } else {
                crate::tr!("Переименовать…")
            },
            if multiple {
                file_menu::Command::BatchRename
            } else {
                file_menu::Command::RenameOne
            },
        );
        if !single || selection.len() == 1 {
            menu.with_state(
                &tools,
                crate::tr!("В корзину…"),
                Some("user-trash-symbolic"),
                state,
                |state| state.action(Action::Trash),
            );
        }
    }
    add_section(&root, &tools);
    let section = gio::Menu::new();
    if !multiple
        && let Some(path) = target
            .clone()
            .or_else(|| entry.is_none().then_some(folder).flatten())
    {
        menu.with_state(
            &section,
            crate::tr!("Свойства"),
            Some("document-properties-symbolic"),
            state,
            {
                let path = path.clone();
                move |state| properties(state, path.clone())
            },
        );
    }
    if !state.file_operations_busy() {
        if !selection.is_empty() {
            let items = selection.clone();
            menu.with_state(
                &section,
                crate::tr!("Цветовая метка…"),
                Some("mark-location-symbolic"),
                state,
                move |state| super::labels::open(state, items.clone()),
            );
        }
        if !multiple
            && let Some((path, identity)) = entry
                .as_ref()
                .filter(|entry| matches!(entry.kind, Kind::File | Kind::Directory))
                .and_then(|entry| Some((entry.location.local_path()?.to_owned(), entry.identity?)))
        {
            menu.with_state(
                &section,
                crate::tr!("Комментарий…"),
                None,
                state,
                move |state| super::comments::open(state, path.clone(), identity),
            );
        }
    }
    if !multiple
        && let Some(path) = target.as_ref().filter(|path| {
            entry.as_ref().is_some_and(|entry| {
                entry.kind == Kind::File && crate::preview::is_image_path(path)
            })
        })
    {
        menu.with_state(
            &section,
            crate::tr!("Открыть в галерее"),
            Some("image-x-generic-symbolic"),
            state,
            {
                let path = path.clone();
                move |state| super::gallery::open(state, i, path.clone())
            },
        );
    }
    add_section(&root, &section);
    if root.n_items() == 0 {
        return;
    }

    let popover = gtk::PopoverMenu::from_model(Some(&root));
    popover.set_has_arrow(false);
    popover.insert_action_group("context", Some(&menu.actions));
    popover.set_parent(&pane.view);
    popover.set_pointing_to(Some(&anchor));
    popover.connect_closed(|menu| {
        let menu = menu.clone();
        glib::idle_add_local_once(move || {
            if menu.parent().is_some() {
                menu.unparent();
            }
        });
    });
    // GTK adds section separators at high-idle priority. Let it size the
    // entire menu on the first popup, rather than clipping its last item.
    let popover = popover.downgrade();
    glib::idle_add_local_once(move || {
        if let Some(popover) = popover.upgrade().filter(|menu| menu.root().is_some()) {
            popover.popup();
        }
    });
}

fn add_section(root: &gio::Menu, section: &gio::Menu) {
    if section.n_items() > 0 {
        root.append_section(None, section);
    }
}

fn add_command(
    menu: &mut Menu,
    section: &gio::Menu,
    state: &Rc<Commander>,
    label: &str,
    command: file_menu::Command,
) {
    menu.with_state(section, label, None, state, move |state| {
        file_menu::activate(state, command)
    });
}

fn is_archive(path: &Path) -> bool {
    let label = path_label(path).to_ascii_lowercase();
    [
        ".zip", ".tar", ".gz", ".tgz", ".bz2", ".tbz2", ".xz", ".txz", ".7z", ".rar",
    ]
    .iter()
    .any(|suffix| label.ends_with(suffix))
}

fn as_file(location: &Location) -> gio::File {
    match location {
        Location::Local(path) => gio::File::for_path(path),
        _ => location.file(),
    }
}

fn content_type(location: &Location) -> glib::GString {
    let name = as_file(location).basename();
    gio::content_type_guess(name.as_deref(), None::<&[u8]>).0
}

fn add_associations(menu: &mut Menu, section: &gio::Menu, state: &Rc<Commander>, entry: &Entry) {
    let apps = gio::Menu::new();
    let file = as_file(&entry.location);
    for app in gio::AppInfo::recommended_for_type(&content_type(&entry.location))
        .into_iter()
        .filter(AppInfoExt::should_show)
        .take(8)
    {
        if entry.location.local_path().is_none() && !app.supports_uris() {
            continue;
        }
        let caption = app.display_name();
        let file = file.clone();
        menu.with_state(&apps, &caption, None, state, move |state| {
            let context = state
                .window
                .upgrade()
                .map(|window| RootExt::display(&window).app_launch_context());
            if let Err(error) = app.launch(std::slice::from_ref(&file), context.as_ref()) {
                state.show_error(crate::tr!("Открыть с помощью"), &error.to_string(), true);
            }
        });
    }
    if entry.location.local_path().is_some() {
        add_command(
            menu,
            &apps,
            state,
            crate::tr!("Выбрать приложение…"),
            file_menu::Command::SystemContext,
        );
    }
    if apps.n_items() > 0 {
        section.append_submenu(Some(crate::tr!("Открыть с помощью")), &apps);
    }
}

pub(super) fn favorite(state: &Rc<Commander>, path: &Path, remove: bool) {
    let settings = &state.preferences.settings;
    let paths = favorite_paths(settings.favorites(), path, remove);
    settings.set_favorites(paths.iter().map(PathBuf::as_path));
    if !remove {
        settings.set(OptionId::History, true);
    }
    if let Some(window) = state.window.upgrade() {
        state.preferences.save_session(state, &window);
    }
    preferences::apply(state);
}

fn favorite_paths(
    existing: impl IntoIterator<Item = PathBuf>,
    path: &Path,
    remove: bool,
) -> Vec<PathBuf> {
    let mut paths = existing
        .into_iter()
        .filter(|favorite| favorite != path)
        .collect::<Vec<_>>();
    if !remove {
        paths.insert(0, path.to_path_buf());
    }
    paths
}

pub(super) fn key(state: &Rc<Commander>, key: gdk::Key, modifiers: gdk::ModifierType) -> bool {
    use gdk::{Key as K, ModifierType as M};
    let pane = &state.panes[state.active.get()];
    let in_list = state
        .window
        .upgrade()
        .and_then(|window| RootExt::focus(&window))
        .is_some_and(|focus| {
            focus == pane.view.clone().upcast::<gtk::Widget>() || focus.is_ancestor(&pane.view)
        });
    if !in_list || modifiers != M::CONTROL_MASK {
        return false;
    }
    match key {
        K::c | K::C | K::x | K::X => {
            if !state.file_operations_busy() || matches!(key, K::c | K::C) {
                set_clipboard(state, pane.selected_files(), matches!(key, K::x | K::X));
            }
        }
        K::v | K::V => {
            if let Some(path) = pane.local_dir() {
                paste(state, path);
            }
        }
        _ => return false,
    }
    true
}

pub(super) fn set_clipboard(state: &Commander, items: Vec<Selected>, cut: bool) {
    if items.is_empty() {
        return;
    }
    if items.len() > FILE_LIMIT {
        state.set_status(crate::tr!(
            "Для буфера обмена выберите не более 1024 объектов."
        ));
        return;
    }
    let uris: Vec<_> = items
        .iter()
        .map(|(path, _)| gio::File::for_path(path).uri())
        .collect();
    let list = uris.join("\r\n") + "\r\n";
    let gnome = format!("{}\n{}", if cut { "cut" } else { "copy" }, uris.join("\n"));
    let provider = gdk::ContentProvider::new_union(&[
        gdk::ContentProvider::for_bytes(URIS, &glib::Bytes::from_owned(list)),
        gdk::ContentProvider::for_bytes(GNOME, &glib::Bytes::from_owned(gnome)),
    ]);
    let clipboard = state.panes[state.active.get()].view.clipboard();
    if clipboard.set_content(Some(&provider)).is_ok() {
        let count = items.len();
        state.clipboard_transfer.replace(Some(Transfer {
            provider,
            items,
            cut,
        }));
        state.set_status(&crate::trf!(
            "Объектов в буфере обмена: {count}",
            count = count
        ));
    } else {
        state.set_status(crate::tr!("Не удалось записать в буфер обмена."));
    }
}

pub(super) fn paste(state: &Rc<Commander>, target: PathBuf) {
    if state.file_operations_busy() {
        return;
    }
    let clipboard = state.panes[state.active.get()].view.clipboard();
    let local = state
        .clipboard_transfer
        .borrow()
        .as_ref()
        .filter(|transfer| clipboard.content().as_ref() == Some(&transfer.provider))
        .map(|transfer| (transfer.items.clone(), transfer.cut));
    if let Some((items, cut)) = local {
        submit_paste(state, target, items, cut, crate::tr!("Из буфера обмена"));
        return;
    }
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let result = read_clipboard(&clipboard).await;
        let Some(state) = weak.upgrade() else {
            return;
        };
        match result {
            Ok((items, cut)) => {
                submit_paste(&state, target, items, cut, crate::tr!("Из буфера обмена"))
            }
            Err(error) => state.set_status(&error),
        }
    });
}

async fn read_clipboard(clipboard: &gdk::Clipboard) -> Result<(Vec<Selected>, bool), String> {
    let (stream, mime) = clipboard
        .read_future(&[GNOME, URIS], glib::Priority::DEFAULT)
        .await
        .map_err(|_| crate::tr!("В буфере обмена нет списка файлов.").to_owned())?;
    let (paths, cut) = parse_clipboard(&read_file_list(&stream).await?, mime == GNOME)?;
    Ok((identities(paths).await?, cut))
}

async fn read_file_list(stream: &gio::InputStream) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    loop {
        let bytes = stream
            .read_bytes_future(16384, glib::Priority::DEFAULT)
            .await
            .map_err(|error| error.to_string())?;
        if bytes.is_empty() {
            break;
        }
        if data.len() + bytes.len() > CLIPBOARD_LIMIT {
            return Err(crate::tr!("Список файлов слишком велик.").into());
        }
        data.extend_from_slice(&bytes);
    }
    Ok(data)
}

async fn identities(paths: Vec<PathBuf>) -> Result<Vec<Selected>, String> {
    gio::spawn_blocking(move || {
        paths
            .into_iter()
            .map(|path| files::FileIdentity::from_path(&path).map(|id| (path, id)))
            .collect::<std::io::Result<Vec<_>>>()
    })
    .await
    .map_err(|_| crate::tr!("Сбой чтения файлов.").to_owned())?
    .map_err(|error| crate::trf!("Не удалось прочитать файл: {error}", error = error))
}

fn parse_clipboard(data: &[u8], gnome: bool) -> Result<(Vec<PathBuf>, bool), String> {
    let text =
        std::str::from_utf8(data).map_err(|_| crate::tr!("Неверный формат списка файлов."))?;
    let mut lines = text.lines();
    let cut = if gnome {
        match lines.next() {
            Some("cut") => true,
            Some("copy") => false,
            _ => return Err(crate::tr!("Неверный формат списка файлов.").into()),
        }
    } else {
        false
    };
    let mut seen = std::collections::HashSet::new();
    let mut paths = Vec::new();
    for uri in lines
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        if !uri.starts_with("file:///") && !uri.starts_with("file://localhost/") {
            return Err(crate::tr!("Вставка поддерживает только локальные файлы.").into());
        }
        let path = gio::File::for_uri(uri)
            .path()
            .filter(|path| path.is_absolute())
            .ok_or(crate::tr!("Недопустимый путь в буфере обмена."))?;
        if seen.insert(path.clone()) {
            paths.push(path);
        }
        if paths.len() > FILE_LIMIT {
            return Err(crate::tr!("В списке больше 1024 объектов.").into());
        }
    }
    if paths.is_empty() {
        return Err(crate::tr!("В буфере обмена нет локальных файлов.").into());
    }
    Ok((paths, cut))
}

fn submit_paste(
    state: &Rc<Commander>,
    target: PathBuf,
    selected: Vec<Selected>,
    cut: bool,
    via: &'static str,
) {
    if !state.can_navigate() || state.file_operations_busy() && cut {
        return;
    }
    let directory = match files::DirectoryIdentity::from_path(&target) {
        Ok(directory) => directory,
        Err(error) => {
            state.set_status(&error.to_string());
            return;
        }
    };
    let verb = if cut {
        crate::tr!("Переместить")
    } else {
        crate::tr!("Скопировать")
    };
    let weak = Rc::downgrade(state);
    state.confirm(
        &crate::trf!("{verb} файлы?", verb = verb),
        &crate::trf!(
            "{via}\nОбъектов: {}\nКуда: {}",
            selected.len(),
            path_label(&target),
            via = via
        ),
        verb,
        false,
        false,
        move || {
            if let Some(state) = weak.upgrade() {
                if let Err(error) = directory.verify(&target) {
                    state.set_status(&error.to_string());
                    return;
                }
                let items = selected
                    .iter()
                    .map(|(path, identity)| (Location::Local(path.clone()), Some(*identity)))
                    .collect();
                if cut {
                    state.start_job(
                        Job::Move {
                            target: target.clone(),
                            directory,
                        },
                        items,
                    );
                } else {
                    state.enqueue_copy(
                        Job::Copy {
                            target: target.clone(),
                            directory,
                            intent: files::CopyIntent::Ordinary,
                        },
                        items,
                        via,
                    );
                }
            }
        },
    );
}

fn properties(state: &Rc<Commander>, path: PathBuf) {
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let query = path.clone();
        let result = gio::spawn_blocking(move || std::fs::symlink_metadata(query)).await;
        let Some(state) = weak.upgrade() else {
            return;
        };
        match result {
            Ok(Ok(metadata)) => {
                use std::os::unix::fs::MetadataExt;
                let name = files::display(path.file_name().unwrap_or(path.as_os_str()));
                let kind = if metadata.is_symlink() {
                    crate::tr!("Символическая ссылка")
                } else if metadata.is_dir() {
                    crate::tr!("Папка")
                } else if metadata.is_file() {
                    crate::tr!("Файл")
                } else {
                    crate::tr!("Специальный объект")
                };
                let size = if metadata.is_file() {
                    crate::panel::size_text(metadata.len())
                } else {
                    "—".into()
                };
                let date = glib::DateTime::from_unix_local(metadata.mtime())
                    .ok()
                    .and_then(|date| date.format("%d.%m.%Y %H:%M:%S").ok())
                    .unwrap_or_default();
                let permissions = format!("{:04o}", metadata.mode() & 0o7777);
                let template = crate::tr!(
                    "Имя: {name}\nТип: {kind}\nПуть: {}\nРазмер: {size}\nИзменён: {date}\nПрава: {:04o}\nUID: {}   GID: {}"
                )
                .replace("{:04o}", &permissions);
                let text = formatx::formatx!(
                    template,
                    path_label(&path),
                    metadata.uid(),
                    metadata.gid(),
                    name = name,
                    kind = kind,
                    size = size,
                    date = date
                )
                .unwrap_or(template);
                file_menu::show_report(&state, crate::tr!("Свойства"), &text);
            }
            Ok(Err(error)) => state.show_error(crate::tr!("Свойства"), &error.to_string(), true),
            Err(_) => state.show_error(
                crate::tr!("Свойства"),
                crate::tr!("Не удалось прочитать свойства файла."),
                true,
            ),
        }
    });
}

pub(super) fn document(
    state: &Rc<Commander>,
    path: PathBuf,
    identity: files::FileIdentity,
    edit: bool,
) {
    if !edit {
        let mime = content_type(&Location::Local(path.clone()));
        preview(state, path, mime.starts_with("image/"), Some(identity));
        return;
    }

    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let query = path.clone();
        let result = gio::spawn_blocking(move || identity.verify(&query)).await;
        let Some(state) = weak.upgrade() else { return };
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                state.show_error(crate::tr!("Правка"), &error.to_string(), true);
                return;
            }
            Err(_) => {
                state.show_error(
                    crate::tr!("Правка"),
                    crate::tr!("Не удалось проверить файл."),
                    true,
                );
                return;
            }
        }
        let Some(editor) = gio::AppInfo::default_for_type("text/plain", false) else {
            state.show_error(
                crate::tr!("Правка"),
                crate::tr!("Назначьте текстовый редактор по умолчанию для текстовых файлов."),
                true,
            );
            return;
        };
        let context = state
            .window
            .upgrade()
            .map(|window| RootExt::display(&window).app_launch_context());
        if let Err(error) = editor.launch(&[gio::File::for_path(path)], context.as_ref()) {
            state.show_error(crate::tr!("Правка"), &error.to_string(), true);
        }
    });
}

fn preview(
    state: &Rc<Commander>,
    path: PathBuf,
    image: bool,
    identity: Option<files::FileIdentity>,
) {
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let limit = preview_limit(image);
        let title = path_label(&path);
        let result = gio::spawn_blocking(move || {
            let mut data = Vec::new();
            if let Some(identity) = identity {
                identity.verify(&path)?;
            }
            file_commands::regular(&path)?
                .take(limit + 1)
                .read_to_end(&mut data)?;
            Ok::<_, std::io::Error>(data)
        })
        .await;
        let Some(state) = weak.upgrade() else {
            return;
        };
        match result {
            Ok(Ok(data)) => preview_data(&state, &title, image, data),
            Ok(Err(error)) => {
                state.show_error(crate::tr!("Быстрый просмотр"), &error.to_string(), true)
            }
            Err(_) => state.show_error(
                crate::tr!("Быстрый просмотр"),
                crate::tr!("Не удалось прочитать файл."),
                true,
            ),
        }
    });
}

pub(super) fn preview_limit(image: bool) -> u64 {
    if image { 16 * 1024 * 1024 } else { 128 * 1024 }
}

pub(super) fn preview_data(state: &Commander, title: &str, image: bool, mut data: Vec<u8>) {
    let limit = preview_limit(image) as usize;
    if image {
        if data.len() <= limit {
            preview_image(state, title, &data);
        } else {
            state.show_error(
                crate::tr!("Быстрый просмотр"),
                crate::tr!("Для встроенного просмотра выберите изображение до 16 МиБ."),
                true,
            );
        }
    } else {
        let truncated = data.len() > limit;
        data.truncate(limit);
        let mut text = String::from_utf8_lossy(&data).replace('\0', "�");
        if truncated {
            text.push_str(crate::tr!("\n… Показаны первые 128 КиБ.\n"));
        }
        file_menu::show_report(state, title, &text);
    }
}

fn preview_image(state: &Commander, title: &str, data: &[u8]) {
    let loader = gdk_pixbuf::PixbufLoader::new();
    loader.connect_size_prepared(|loader, width, height| {
        if width.max(height) > 1600 {
            let ratio = 1600.0 / f64::from(width.max(height));
            loader.set_size(
                (f64::from(width) * ratio).max(1.0) as i32,
                (f64::from(height) * ratio).max(1.0) as i32,
            );
        }
    });
    let loaded = loader.write(data).and_then(|()| loader.close());
    if let Err(error) = loaded {
        let _ = loader.close();
        state.show_error(crate::tr!("Быстрый просмотр"), &error.to_string(), true);
        return;
    }
    let (Some(pixbuf), Some(window)) = (loader.pixbuf(), state.window.upgrade()) else {
        return;
    };
    let picture = gtk::Picture::for_paintable(&gdk::Texture::for_pixbuf(&pixbuf));
    picture.set_vexpand(true);
    let dialog = gtk::Dialog::builder()
        .title(title)
        .transient_for(&window)
        .default_width(760)
        .default_height(540)
        .build();
    dialog.content_area().append(&picture);
    dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removing_one_local_pin_keeps_the_other_pins() {
        let first = PathBuf::from("/work/first");
        let second = PathBuf::from("/work/second");
        let remaining = favorite_paths([first.clone(), second.clone()], &first, true);
        assert_eq!(remaining, vec![second.clone()]);
        let added = favorite_paths(remaining, &first, false);
        assert_eq!(added, vec![first.clone(), second]);
    }

    #[test]
    fn parses_gnome_cut_and_uri_lists() {
        let (paths, cut) =
            parse_clipboard(b"cut\nfile:///tmp/a%20b\nfile:///tmp/a%20b", true).unwrap();
        assert!(cut);
        assert_eq!(paths, [PathBuf::from("/tmp/a b")]);
        let (_, cut) = parse_clipboard(b"# comment\r\nfile:///tmp/a\r\n", false).unwrap();
        assert!(!cut);
        assert!(parse_clipboard(b"file://remote/tmp/a\n", false).is_err());
        assert!(parse_clipboard(b"move\nfile:///tmp/a\n", true).is_err());
    }
}
