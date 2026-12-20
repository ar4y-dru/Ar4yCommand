use std::{
    cell::RefCell,
    collections::HashSet,
    path::{Path, PathBuf},
    rc::Rc,
};

use gtk::{gio, glib, pango, prelude::*};

use super::{Commander, Job, JobItem, path_label};
use crate::{
    files::{self, DirectoryIdentity, FileIdentity},
    locations::{Entry, Kind, Location},
};

const TITLE: &str = "Файловая полка";
const ADD: &str = "Добавить на файловую полку";
const MAX_ITEMS: usize = 1024;

#[derive(Default)]
pub(super) struct Shelf {
    items: RefCell<Vec<Item>>,
    dialog: glib::WeakRef<gtk::Dialog>,
}

#[derive(Clone)]
struct Item {
    path: PathBuf,
    identity: FileIdentity,
}

fn source(entry: &Entry) -> Option<(&Path, FileIdentity)> {
    if entry.kind != Kind::File {
        return None;
    }
    entry.location.local_path().zip(entry.identity)
}

pub(super) fn supports(entry: &Entry) -> bool {
    source(entry).is_some()
}

impl Shelf {
    fn insert(&self, entries: &[Entry]) -> String {
        let mut items = self.items.borrow_mut();
        let mut paths: HashSet<_> = items.iter().map(|item| item.path.clone()).collect();
        let (mut added, mut duplicates, mut unsupported, mut overflow) = (0, 0, 0, 0);
        for entry in entries {
            let Some((path, identity)) = source(entry) else {
                unsupported += 1;
                continue;
            };
            if paths.contains(path) {
                duplicates += 1;
            } else if items.len() >= MAX_ITEMS {
                overflow += 1;
            } else {
                let path = path.to_owned();
                paths.insert(path.clone());
                items.push(Item { path, identity });
                added += 1;
            }
        }
        let mut status = crate::trf!("Добавлено на полку: {added}.", added = added);
        for (count, label) in [
            (duplicates, crate::tr!("Уже на полке")),
            (unsupported, crate::tr!("Неподдерживаемых объектов")),
            (overflow, crate::tr!("Не поместилось")),
        ] {
            if count != 0 {
                status.push_str(&format!(" {label}: {count}."));
            }
        }
        status
    }

    fn copy_items(&self, target: &Path) -> (Vec<JobItem>, usize) {
        let items = self.items.borrow();
        let copies: Vec<_> = items
            .iter()
            .filter(|item| item.path.parent() != Some(target))
            .map(|item| (Location::Local(item.path.clone()), Some(item.identity)))
            .collect();
        let skipped = items.len() - copies.len();
        (copies, skipped)
    }
}

pub(super) fn add_entries(state: &Commander, entries: &[Entry]) {
    if entries.is_empty() {
        state.set_status(crate::tr!(
            "Выделите обычные локальные файлы для файловой полки."
        ));
    } else if !state.shelf.dialog.upgrade().is_some_and(|d| d.is_visible()) {
        state.set_status(&state.shelf.insert(entries));
    }
}

pub(super) fn menu(state: &Rc<Commander>, window: &gtk::ApplicationWindow) -> gio::Menu {
    let menu = gio::Menu::new();
    for (id, label, run) in [
        (
            "file-shelf-add",
            crate::tr!(ADD),
            add_selection as fn(&Rc<Commander>),
        ),
        ("file-shelf", crate::tr!("Файловая полка…"), open),
    ] {
        let action = gio::SimpleAction::new(id, None);
        let weak = Rc::downgrade(state);
        action.connect_activate(move |_, _| {
            if let Some(state) = weak.upgrade() {
                run(&state);
            }
        });
        window.add_action(&action);
        menu.append(Some(label), Some(&format!("win.{id}")));
    }
    menu
}

fn add_selection(state: &Rc<Commander>) {
    let pane = &state.panes[state.active.get()];
    if !pane.loading.get() {
        add_entries(state, &pane.selected_entries());
    }
}

struct Target {
    pane: usize,
    path: PathBuf,
    identity: DirectoryIdentity,
}

fn label() -> gtk::Label {
    gtk::Label::builder().xalign(0.0).wrap(true).build()
}

fn populate(store: &gio::ListStore, items: &[Item]) {
    let rows: Vec<_> = items
        .iter()
        .cloned()
        .map(glib::BoxedAnyObject::new)
        .collect();
    store.splice(0, store.n_items(), &rows);
}

fn factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let row = gtk::Box::new(gtk::Orientation::Vertical, 2);
        row.set_margin_start(10);
        row.set_margin_end(10);
        row.set_margin_top(5);
        row.set_margin_bottom(5);
        for dim in [false, true] {
            let label = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::Middle)
                .build();
            if dim {
                label.add_css_class("dim-label");
            }
            row.append(&label);
        }
        item.set_child(Some(&row));
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let object = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
        let source = object.borrow::<Item>();
        let row = item.child().and_downcast::<gtk::Box>().unwrap();
        let name = row.first_child().and_downcast::<gtk::Label>().unwrap();
        let parent = row.last_child().and_downcast::<gtk::Label>().unwrap();
        name.set_text(&files::display(source.path.file_name().unwrap_or_default()));
        parent.set_text(&source.path.parent().map(path_label).unwrap_or_default());
        row.set_tooltip_text(Some(&path_label(&source.path)));
    });
    factory
}

pub(super) fn open(state: &Rc<Commander>) {
    if let Some(dialog) = state.shelf.dialog.upgrade().filter(|d| d.is_visible()) {
        dialog.present();
        return;
    }
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title(crate::tr!(TITLE))
        .transient_for(&window)
        .modal(true)
        .default_width(620)
        .default_height(440)
        .build();
    state.shelf.dialog.set(Some(&dialog));
    dialog.add_button(crate::tr!("Закрыть"), gtk::ResponseType::Close);
    let copy = dialog.add_button(crate::tr!("Копировать…"), gtk::ResponseType::Accept);
    copy.add_css_class("suggested-action");
    dialog.set_default_response(gtk::ResponseType::Close);
    let content = dialog.content_area();
    content.set_spacing(10);
    content.set_margin_top(14);
    content.set_margin_bottom(14);
    content.set_margin_start(16);
    content.set_margin_end(16);
    let hint = label();
    hint.set_text(crate::tr!(
        "Список хранится до закрытия окна. Добавление и удаление позиций не меняют файлы."
    ));
    hint.add_css_class("dim-label");
    content.append(&hint);

    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    populate(&store, &state.shelf.items.borrow());
    let selection = gtk::MultiSelection::new(Some(store.clone()));
    let list = gtk::ListView::new(Some(selection.clone()), Some(factory()));
    list.set_show_separators(true);
    list.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Файлы на полке"
    ))]);
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .has_frame(true)
        .child(&list)
        .build();
    let empty = label();
    empty.set_text(crate::tr!("На полке пока нет файлов."));
    empty.set_halign(gtk::Align::Center);
    empty.set_valign(gtk::Align::Center);
    let stack = gtk::Stack::new();
    stack.add_named(&scroll, Some("files"));
    stack.add_named(&empty, Some("empty"));
    stack.set_vexpand(true);
    let heading = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let count = label();
    count.set_hexpand(true);
    let clear = gtk::Button::with_label(crate::tr!("Очистить список"));
    clear.set_sensitive(false);
    let remove = gtk::Button::with_label(crate::tr!("Убрать выбранные"));
    remove.set_sensitive(false);
    heading.append(&count);
    heading.append(&clear);
    heading.append(&remove);
    content.append(&heading);
    content.append(&stack);

    // Snapshots of the paths shown by the picker, not whatever is in those
    // panels by the time the user confirms or the queued job starts.
    let targets: Rc<Vec<_>> = Rc::new(
        state
            .panes
            .iter()
            .enumerate()
            .filter_map(|(pane, panel)| {
                let path = panel.local_dir().filter(|_| !panel.loading.get())?;
                let identity = DirectoryIdentity::from_path(&path).ok()?;
                Some(Target {
                    pane,
                    path,
                    identity,
                })
            })
            .collect(),
    );
    let panel_names: Vec<_> = targets
        .iter()
        .map(|target| state.panes[target.pane].name)
        .collect();
    let picker = gtk::DropDown::from_strings(&panel_names);
    picker.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Папка назначения"
    ))]);
    let destination = label();
    destination.set_ellipsize(pango::EllipsizeMode::Middle);
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.append(&gtk::Label::new(Some(crate::tr!("Куда копировать:"))));
    footer.append(&picker);
    content.append(&footer);
    content.append(&destination);
    footer.set_visible(!targets.is_empty());
    let show_destination = {
        let targets = targets.clone();
        let destination = destination.clone();
        move |picker: &gtk::DropDown| {
            if let Some(target) = targets.get(picker.selected() as usize) {
                let path = path_label(&target.path);
                destination.set_text(&path);
                destination.set_tooltip_text(Some(&path));
            } else {
                destination.set_text(crate::tr!("Откройте локальный каталог в одной из панелей."));
                destination.set_tooltip_text(None);
            }
        }
    };
    let peer = 1 - state.active.get();
    if let Some(index) = targets.iter().position(|target| target.pane == peer) {
        picker.set_selected(index as u32);
    }
    show_destination(&picker);
    picker.connect_selected_notify(show_destination);
    let feedback = label();
    feedback.set_visible(false);
    content.append(&feedback);

    let update = {
        let copy = copy.downgrade();
        let clear = clear.downgrade();
        let available = !targets.is_empty();
        move |num| {
            count.set_text(&crate::trf!("Файлов на полке: {num}", num = num));
            stack.set_visible_child_name(if num == 0 { "empty" } else { "files" });
            if let Some(copy) = copy.upgrade() {
                copy.set_sensitive(num != 0 && available);
            }
            if let Some(clear) = clear.upgrade() {
                clear.set_sensitive(num != 0);
            }
        }
    };
    update(store.n_items());
    let weak = remove.downgrade();
    selection.connect_selection_changed(move |selection, _, _| {
        if let Some(remove) = weak.upgrade() {
            remove.set_sensitive(!selection.selection().is_empty());
        }
    });
    let update_remove = update.clone();
    let store_remove = store.clone();
    let weak = Rc::downgrade(state);
    let notice = feedback.clone();
    remove.connect_clicked(move |remove| {
        let Some(state) = weak.upgrade() else {
            return;
        };
        let selected = selection.selection();
        let mut items = state.shelf.items.borrow_mut();
        let mut pos = 0;
        items.retain(|_| {
            let keep = !selected.contains(pos);
            pos += 1;
            keep
        });
        populate(&store_remove, &items);
        update_remove(store_remove.n_items());
        remove.set_sensitive(false);
        notice.set_visible(false);
    });
    let update_clear = update.clone();
    let remove_clear = remove.downgrade();
    let weak = Rc::downgrade(state);
    let notice = feedback.clone();
    clear.connect_clicked(move |clear| {
        let Some(state) = weak.upgrade() else {
            return;
        };
        state.shelf.items.borrow_mut().clear();
        populate(&store, &state.shelf.items.borrow());
        update_clear(0);
        clear.set_sensitive(false);
        if let Some(remove) = remove_clear.upgrade() {
            remove.set_sensitive(false);
        }
        notice.set_text(crate::tr!(
            "Файловая полка очищена. Файлы на диске не изменены."
        ));
        notice.set_visible(true);
    });
    let weak = Rc::downgrade(state);
    dialog.connect_response(move |dialog, response| {
        if response != gtk::ResponseType::Accept {
            dialog.close();
        } else if let (Some(state), Some(target)) =
            (weak.upgrade(), targets.get(picker.selected() as usize))
        {
            if !state.can_navigate() {
                feedback.set_text(crate::tr!("Дождитесь завершения файловой операции."));
                feedback.set_visible(true);
                return;
            }
            let (items, skipped) = state.shelf.copy_items(&target.path);
            if items.is_empty() {
                feedback.set_text(crate::tr!("Все файлы с полки уже находятся в этой папке."));
                feedback.set_visible(true);
                return;
            }
            dialog.close();
            confirm(&state, target, items, skipped);
        }
    });
    dialog.present();
}

fn confirm(state: &Rc<Commander>, target: &Target, items: Vec<JobItem>, skipped: usize) {
    let count = items.len();
    let mut detail = crate::trf!(
        "Файлов: {count}\nКуда: {}",
        path_label(&target.path),
        count = count
    );
    if skipped != 0 {
        detail.push_str(&crate::trf!(
            "\nУже в папке назначения: {skipped} (будут пропущены).",
            skipped = skipped
        ));
    }
    detail.push_str(crate::tr!(
        "\nПри совпадении имён можно пропустить файл или сохранить обе копии."
    ));
    let job = Job::Copy {
        target: target.path.clone(),
        directory: target.identity,
        intent: files::CopyIntent::Shelf,
    };
    let weak = Rc::downgrade(state);
    state.confirm(
        crate::tr!("Скопировать файлы с полки?"),
        &detail,
        crate::tr!("Копировать"),
        false,
        true,
        move || {
            if let Some(state) = weak.upgrade() {
                state.enqueue_copy(
                    job.clone(),
                    items.clone(),
                    &format!("{} ({count})", crate::tr!(TITLE)),
                );
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io, os::unix::fs::symlink};

    #[test]
    fn collects_regular_files_in_order_and_skips_files_already_at_destination() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let first = root.path().join("first");
        let second = root.path().join("second");
        fs::create_dir_all(first.join("subdir"))?;
        fs::create_dir(&second)?;
        fs::write(first.join("same-name"), "first")?;
        fs::write(second.join("same-name"), "second")?;
        symlink("same-name", first.join("link"))?;
        let shelf = Shelf::default();
        assert_eq!(
            shelf.insert(&files::scan(&first, false)?.entries),
            "Добавлено на полку: 1. Неподдерживаемых объектов: 2."
        );
        let entries = files::scan(&second, false)?.entries;
        shelf.insert(&entries);
        assert_eq!(
            shelf.insert(&entries),
            "Добавлено на полку: 0. Уже на полке: 1."
        );
        let (all, skipped) = shelf.copy_items(root.path());
        let names: Vec<_> = all
            .iter()
            .map(|(location, _)| location.local_path().unwrap().to_owned())
            .collect();
        assert_eq!(names, [first.join("same-name"), second.join("same-name")]);
        assert_eq!(skipped, 0);
        let (copies, skipped) = shelf.copy_items(&first);
        assert_eq!(copies, all[1..]);
        assert_eq!(skipped, 1);
        Ok(())
    }

    #[test]
    fn adding_the_same_path_does_not_replace_a_stale_snapshot() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("note.txt");
        fs::write(&path, "original")?;
        let original = FileIdentity::from_path(&path)?;
        let shelf = Shelf::default();
        shelf.insert(&files::scan(root.path(), false)?.entries);
        fs::rename(&path, root.path().join(".old"))?;
        fs::write(&path, "replacement")?;
        shelf.insert(&files::scan(root.path(), false)?.entries);
        let (copies, _) = shelf.copy_items(&root.path().join("destination"));
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].1, Some(original));
        assert!(original.verify(&path).is_err());
        Ok(())
    }
}
