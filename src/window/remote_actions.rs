use std::collections::HashMap;

use super::*;
use crate::locations::{Entry, RemoteIdentity};

const NO_FOLLOW: gio::FileCopyFlags =
    gio::FileCopyFlags::NOFOLLOW_SYMLINKS.union(gio::FileCopyFlags::NO_FALLBACK_FOR_MOVE);
const REMOTE_ONLY: &str = "Выберите файлы или папки внутри сетевого ресурса.";
const UNVERIFIED: &str =
    "Нет данных для проверки выбранного сетевого объекта. Обновите панель и выберите его заново.";

#[derive(Clone)]
enum Request {
    NewFolder(String),
    Rename(String),
    Move(Location),
    Trash,
    Delete,
}

#[derive(Clone)]
pub(super) struct Operation {
    request: Request,
    // JobItem also serves local files. Keep the immutable, URI-bound remote
    // snapshots with this job so the worker never reads the live panel.
    snapshots: Arc<HashMap<RemoteUri, RemoteIdentity>>,
}

impl Operation {
    fn new(request: Request, snapshots: HashMap<RemoteUri, RemoteIdentity>) -> Self {
        Self {
            request,
            snapshots: Arc::new(snapshots),
        }
    }

    pub fn description(&self) -> String {
        match &self.request {
            Request::NewFolder(name) => crate::trf!("Создание сетевой папки «{name}»", name = name),
            Request::Rename(name) => crate::trf!("Сетевое переименование в «{name}»", name = name),
            Request::Move(target) => crate::trf!("Сетевое перемещение в {}", target.label()),
            Request::Trash => crate::tr!("Сетевая корзина").into(),
            Request::Delete => crate::tr!("Удаление сетевых объектов").into(),
        }
    }

    pub fn run(&self, source: &Location, cancel: &gio::Cancellable) -> Result<bool, String> {
        let Location::Remote(uri) = source else {
            return Err(REMOTE_ONLY.into());
        };
        if !source.is_transfer_remote() {
            return Err(REMOTE_ONLY.into());
        }
        let file = uri.file();
        let verify = || {
            self.snapshots
                .get(uri)
                .ok_or(UNVERIFIED)?
                .verify(&file, cancel)
        };
        let result = match &self.request {
            Request::NewFolder(name) => file.child(valid_name(name)?).make_directory(Some(cancel)),
            Request::Rename(name) => {
                let parent = file
                    .parent()
                    .ok_or(crate::tr!("У объекта нет родительской папки."))?;
                let target = parent.child(valid_name(name)?);
                if target.equal(&file) {
                    return Ok(false);
                }
                verify()?;
                file.move_(&target, NO_FOLLOW, Some(cancel), None)
            }
            Request::Move(target) => {
                if !same_mount(source, target) {
                    return Err(crate::tr!(
                        "Перемещение доступно только в пределах одного сетевого ресурса."
                    )
                    .into());
                }
                let Some(directory) = target.file() else {
                    return Err(crate::tr!(
                        "Перемещение доступно только для локальных и сетевых GIO-расположений."
                    )
                    .into());
                };
                let basename = file.basename().ok_or(crate::tr!("У объекта нет имени."))?;
                let basename = basename
                    .file_name()
                    .ok_or(crate::tr!("Недопустимое имя объекта."))?;
                let target = directory.child(basename);
                if directory.equal(&file) || directory.has_prefix(&file) || target.equal(&file) {
                    return Err(crate::tr!(
                        "Нельзя переместить объект в него самого или во вложенную папку."
                    )
                    .into());
                }
                verify()?;
                file.move_(&target, NO_FOLLOW, Some(cancel), None)
            }
            Request::Trash => {
                verify()?;
                file.trash(Some(cancel))
            }
            Request::Delete => {
                verify()?;
                file.delete(Some(cancel))
            }
        };
        result.map(|()| true).map_err(|error| {
            if matches!(self.request, Request::Trash) && error.matches(gio::IOErrorEnum::NotSupported) {
                crate::tr!("Сервер не поддерживает корзину. Для файлов и пустых папок откройте в контекстном меню «Удалить без корзины…».").into()
            } else {
                error.to_string()
            }
        })
    }
}

fn valid_name(value: &str) -> Result<&str, String> {
    if value.contains('\\') {
        return Err(crate::tr!("Имя не должно содержать обратную косую черту.").into());
    }
    crate::file_commands::name(value).map_err(|e| e.to_string())
}

fn same_mount(left: &Location, right: &Location) -> bool {
    if !left.is_transfer_remote() || !right.is_transfer_remote() {
        return false;
    }
    let (Location::Remote(left), Location::Remote(right)) = (left, right) else {
        return false;
    };
    let split = |value: &RemoteUri| {
        let uri = glib::Uri::parse(value.as_str(), glib::UriFlags::ENCODED).ok()?;
        let scheme = uri.scheme();
        let share = (scheme == "smb").then(|| {
            uri.path()
                .split('/')
                .nth(1)
                .unwrap_or_default()
                .to_lowercase()
        });
        Some((scheme, uri.host()?.to_lowercase(), uri.port(), share))
    };
    split(left).zip(split(right)).is_some_and(|(a, b)| a == b)
}

pub(super) fn can_move(left: Option<&Location>, right: Option<&Location>) -> bool {
    left.zip(right)
        .is_some_and(|(left, right)| left != right && same_mount(left, right))
}

pub(super) fn start(state: &Rc<Commander>, i: usize, current: &Location, action: Action) {
    match action {
        Action::NewFolder => {
            if let Location::Remote(uri) = current {
                prompt(state, uri.clone(), "", None);
            }
        }
        Action::Move => {
            let peer = &state.panes[1 - i];
            let target = peer.location.borrow().clone();
            if !peer.loading.get() && can_move(Some(current), target.as_ref()) {
                confirm(state, i, Request::Move(target.unwrap()));
            } else {
                state.set_status(&crate::tr!("Для перемещения откройте другую папку того же сетевого ресурса. Между ресурсами используйте F5.").replace("F5",&shortcuts::label(state,Action::Copy)));
            }
        }
        Action::Trash => confirm(state, i, Request::Trash),
        Action::Copy => {
            state.set_status(crate::tr!("Откройте папку назначения в соседней панели."))
        }
        _ => (),
    }
}

fn selection(entry: &Entry) -> Result<(&RemoteUri, &RemoteIdentity), &'static str> {
    let Location::Remote(uri) = &entry.location else {
        return Err(REMOTE_ONLY);
    };
    if !entry.location.is_transfer_remote()
        || !matches!(entry.kind, Kind::File | Kind::Directory | Kind::Link)
    {
        return Err(REMOTE_ONLY);
    }
    Ok((uri, entry.remote_identity.as_ref().ok_or(UNVERIFIED)?))
}

pub(super) fn rename(state: &Rc<Commander>, i: usize, cursor: bool) {
    let pane = &state.panes[i];
    let mut selected = if cursor {
        pane.cursor_index()
            .and_then(|row| pane.item(row))
            .into_iter()
            .collect()
    } else {
        pane.selected_entries()
    };
    if selected.is_empty() && cursor {
        selected = pane.selected_entries();
    }
    let [entry] = selected.as_slice() else {
        state.set_status(crate::tr!("Для переименования выберите один объект."));
        return;
    };
    let (uri, identity) = match selection(entry) {
        Ok(selection) => selection,
        Err(error) => {
            state.set_status(error);
            return;
        }
    };
    let name = uri
        .file()
        .basename()
        .and_then(|name| name.to_str().map(str::to_owned));
    if let Some(name) = name {
        prompt(state, uri.clone(), &name, Some(identity.clone()));
    }
}

pub(super) fn remove(state: &Rc<Commander>, i: usize) {
    confirm(state, i, Request::Delete);
}

fn confirm(state: &Rc<Commander>, i: usize, request: Request) {
    if state.file_operations_busy() || state.panes[i].loading.get() {
        return;
    }
    let entries = state.panes[i].selected_entries();
    if entries.is_empty() {
        state.set_status(REMOTE_ONLY);
        return;
    }
    let mut snapshots = HashMap::with_capacity(entries.len());
    let mut items: Vec<JobItem> = Vec::with_capacity(entries.len());
    for entry in entries {
        let (uri, identity) = match selection(&entry) {
            Ok(selection) => selection,
            Err(error) => {
                state.set_status(&format!("{}: {error}", entry.name));
                return;
            }
        };
        if snapshots.insert(uri.clone(), identity.clone()).is_some() {
            state.set_status(crate::tr!(
                "Сетевой объект выбран дважды. Обновите панель и повторите выбор."
            ));
            return;
        }
        items.push((entry.location, None));
    }
    let (title, caption, detail) = match &request {
        Request::Move(target) => (
            crate::tr!("Переместить по сети?"),
            crate::tr!("Переместить"),
            crate::trf!("Куда: {}\nСовпадающие имена не заменяются.", target.label()),
        ),
        Request::Trash => (
            crate::tr!("Отправить серверные объекты в корзину?"),
            crate::tr!("В корзину"),
            crate::tr!("Если на сервере нет корзины, ничего не будет удалено.").into(),
        ),
        Request::Delete => (
            crate::tr!("Удалить с сервера без корзины?"),
            crate::tr!("Удалить"),
            crate::tr!("Файлы удалятся безвозвратно. Непустые папки останутся на месте.").into(),
        ),
        _ => return,
    };
    let names = items
        .iter()
        .take(5)
        .map(|(entry, _)| entry.label())
        .collect::<Vec<_>>()
        .join("\n");
    let weak = Rc::downgrade(state);
    let destructive = matches!(request, Request::Delete | Request::Trash);
    let action = Operation::new(request, snapshots);
    state.confirm(
        title,
        &crate::trf!(
            "{detail}\nОбъектов: {}\n{names}",
            items.len(),
            detail = detail,
            names = names
        ),
        caption,
        destructive,
        false,
        move || {
            if let Some(state) = weak.upgrade() {
                state.start_job(Job::Remote(action.clone()), items.clone());
            }
        },
    );
}

fn prompt(state: &Rc<Commander>, uri: RemoteUri, current: &str, snapshot: Option<RemoteIdentity>) {
    let Some(window) = state.window.upgrade() else {
        return;
    };
    let location = Location::Remote(uri.clone());
    let new_folder = snapshot.is_none();
    let title = if new_folder {
        crate::tr!("Новая сетевая папка")
    } else {
        crate::tr!("Переименовать на сервере")
    };
    let dialog = gtk::Dialog::builder()
        .title(title)
        .transient_for(&window)
        .modal(true)
        .default_width(480)
        .build();
    dialog.add_button(crate::tr!("Отмена"), gtk::ResponseType::Cancel);
    let ok = dialog.add_button(
        if new_folder {
            crate::tr!("Создать")
        } else {
            crate::tr!("Переименовать")
        },
        gtk::ResponseType::Accept,
    );
    ok.add_css_class("suggested-action");
    ok.set_sensitive(!current.is_empty());
    dialog.set_default_response(gtk::ResponseType::Accept);
    let input = gtk::Entry::builder()
        .placeholder_text(crate::tr!("Имя"))
        .text(current)
        .activates_default(true)
        .build();
    input.update_property(&[gtk::accessible::Property::Label(crate::tr!("Имя"))]);
    input.connect_changed(move |input| ok.set_sensitive(valid_name(&input.text()).is_ok()));
    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    content.set_spacing(8);
    content.append(
        &gtk::Label::builder()
            .label(location.label())
            .ellipsize(pango::EllipsizeMode::Middle)
            .xalign(0.0)
            .build(),
    );
    content.append(&input);
    let weak = Rc::downgrade(state);
    let read = input.clone();
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Accept {
            let text = read.text();
            if let (Ok(name), Some(state)) = (valid_name(&text), weak.upgrade()) {
                let action = if let Some(snapshot) = &snapshot {
                    Operation::new(
                        Request::Rename(name.into()),
                        HashMap::from([(uri.clone(), snapshot.clone())]),
                    )
                } else {
                    Operation::new(Request::NewFolder(name.into()), HashMap::new())
                };
                state.start_job(Job::Remote(action), vec![(location.clone(), None)]);
            }
        }
        dialog.close();
    });
    dialog.present();
    input.grab_focus();
    input.select_region(0, -1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(uri: &str) -> Location {
        Location::Remote(RemoteUri::parse(uri).unwrap())
    }

    #[test]
    fn operations_cannot_escape_to_another_share_or_use_parent_names() {
        let left = location("smb://server/share/a");
        for (uri, allowed) in [
            ("smb://server/share/b", true),
            ("smb://server/other/b", false),
            ("smb://other/share/b", false),
            ("sftp://server/share/b", false),
            ("smb://server/", false),
        ] {
            assert_eq!(can_move(Some(&left), Some(&location(uri))), allowed);
        }
        for name in ["..", ".", "a/b", r"a\b", "", "\0"] {
            assert!(valid_name(name).is_err());
        }
        assert_eq!(valid_name("Новая папка").unwrap(), "Новая папка");
    }

    #[test]
    fn every_remote_mutation_requires_a_snapshot_for_the_selected_uri() {
        let source = location("smb://127.0.0.1/share/selected");
        let cancel = gio::Cancellable::new();
        for request in [
            Request::Rename("different".into()),
            Request::Move(location("smb://127.0.0.1/share/target")),
            Request::Trash,
            Request::Delete,
        ] {
            let operation = Operation::new(request, HashMap::new());
            assert_eq!(operation.run(&source, &cancel), Err(UNVERIFIED.into()));
        }
    }
}
